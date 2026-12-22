# Vigie: design

Vigie is a standalone to-do collector with an integrator API. This document is the design of what exists; `crates/`
is the source of truth for details. [integration.md](integration.md) is the integrator's contract (§3 summarises it).
Code comments cite section numbers (§) of this file.

Terms: *the integrator* calls Vigie's API and receives its events; *the host* is the application whose snapshot
Vigie can import and whose tickets and workspaces its to-dos link to; *a receiver* is a webhook endpoint; *the owner*
is the person whose inbox it is (caller `user`).

## 0. Summary

- Scouts read Slack, Gmail, WhatsApp and iMessage, judge messages through Mimic or OMP and record each
  finding as a to-do at once, with no review step, in one SQLite database (to-dos and follow-ups). A message the judge
  cannot settle is a to-do too, its doubt in the text. A finding whose date (its `due`, a commitment's, a calendar
  event's start) passed before the scan is LOW at most, whatever the judge rated it. A source's first scan reads from
  now − `scout.backfill-days` (default 10). There is one inbox, shared by every workspace.
- `vigied` is the daemon (HTTP API, scheduler, event outbox); `vigie` is the CLI.
- Vigie collects and keeps state; it never dispatches a to-do to a person or a session. The integrator does that and
  records the outcome through the API (§3.2).
- Events leave through optional delivery channels (§3.3), signed and at least once. Events arrive at
  `POST /v1/events` (§3.4).
- It runs on a Mac or a server without code changes (§2.5). No TLS: loopback or a private network only.

## 1. Components

### 1.1 Repository and crates

A Cargo workspace, edition 2024. Lints: clippy pedantic plus `unwrap_used`, `expect_used`, `panic`,
`indexing_slicing` and the lossy casts, all errors under CI's `-D warnings`; `unsafe_code` forbidden.

| Crate | Purpose |
|---|---|
| `vigie-core` | `Clock`, `Env`, `Error` (the `Refused/NotFound/Unavailable/Internal` kinds and their HTTP mapping), `vigie.json`, state and config dirs, ids, levels, citations, JSON helpers, `template::render` |
| `vigie-db` | `Db`, `schema.sql` and the migrations, `next_id` over one sequence |
| `vigie-store` | to-dos, journal and undo, sources, ticket links, FTS search, bands and facets, cursors, scan findings, dedupe, commitments, follow-up rows, prompts, outbox writes |
| `vigie-model` | Mimic Messages and OMP Responses, JSON replies, the calendar tool loop (§1.7, §1.8) |
| `vigie-channels` | MCP client and OAuth logins, Slack/Gmail/WhatsApp/iMessage over MCP, channel config, time parsing, secrets |
| `vigie-scout` | probe, fetch, judge, record findings, tracker, prefilter, icons, pauses, scheduler |
| `vigie-actions` | follow-up runs, replies, calendar orders |
| `vigie-notify` | ntfy pushes, the verdict collector, the daily backup |
| `vigie-hooks` | event delivery (outbox sender, webhook channel, retry, signing) and the event inbox (§3.3, §3.4) |
| `vigie-api` | axum router, OpenAPI (utoipa), token gate, the verb runner |
| `vigie-import` | import of a host's snapshot bundle and the dry-run report (§6) |
| `vigied` | the daemon binary |
| `vigie` | the CLI binary: a thin client of `vigied` over HTTP, plus `init`, `secret` |
| `vigie-testkit` | in-process fakes (Mimic, MCP, channels, a webhook receiver) and seeds |

### 1.2 Daemon `vigied`

- One process, tokio, kept running by launchd (Mac) or a systemd user unit (server); §2.5.
- Listens on `vigie.json` `listen`, default `127.0.0.1:8790`. Refuses a non-loopback address unless
  `listen_public: true` (a private-network address on a server).
- At boot, in order:
  1. Open and migrate `vigie.db` (schema version 5).
  2. Close scans left open (`close_open_scans`).
  3. Ensure the `notify-sync` and `vigie-backup` schedule rows, and a `scout-scan:<source>` row for every
     `scout_scans` row that has none.
  4. Start the scheduler (§1.6).
  5. Start the outbox sender (§3.3).
  6. Serve HTTP.
- Other background tasks: calendar orders (one tokio task each, §1.8), the MCP token refresher.
- Logs: `tracing` to stderr (captured by launchd/systemd) and `state/logs/vigied.log`, rotated daily, 14 files kept.
- Shutdown on SIGTERM or SIGINT: stop accepting, stop the scheduler, give running scans, firings and calendar orders
  30 s to reach their next ack point, let the sender finish the attempt in flight, exit.

### 1.3 CLI `vigie`

- `vigie todo|scout|notify|notify-sync …`: each leaf is posted to `POST /v1/verb`, the runner the API exposes, so
  one implementation serves the CLI and any integrator. `GET /v1/verbs` lists the leaves, their options and access
  class (`any`, `main`, `user`, `local`):
  - `todo add|list|postpone|set-title|set-state|undo|reply-draft|reply-decide|followups|followup-draft|followup-send|followup-accept|followup-lookup|followup-apply|followup-dismiss|resolve-chats|set-level|reset`;
  - `scout enable|disable|sources|add|remove|show|prefilter-report`;
  - `notify`, `notify-sync`.
- Local commands that open the state dir and need no daemon:
  - `vigie init [--service]`: creates the state and config dirs, `vigie.json`, `vigie.db`, the service token, the CLI
    token and the webhook key; prints the service token and the webhook key once, for the integrator. `--service`
    writes the launchd agent or the systemd user unit (§2.5), and on an install that exists does only that.
  - `vigie secret set|delete|list` (§2.2).
- Commands that call `vigied`:
  - every verb leaf;
  - `vigie import --bundle <tar> [--dry-run | --replace | --config-only]` (`POST /v1/import`, §6);
  - `vigie mcp-auth login|logout|status` (§2.3);
  - `vigie health` (adds this clock's skew), `vigie outbox list [--all] | retry <id>` (§3.3), `vigie backup`.
- The CLI reads `VIGIE_URL` (else `vigie.json` `listen`) and `VIGIE_TOKEN` (else `state/cli-token`). The CLI token
  always runs as caller `user`, whatever `Vigie-Caller` says.

### 1.4 State and configuration directories

| Path | Content | Mode |
|---|---|---|
| `$VIGIE_STATE_DIR`, default `~/.local/state/vigie/` | state dir | 0700 |
| `state/vigie.db` (+ `-wal`, `-shm`) | the database (§1.5) | 0600 |
| `state/vigie.db.backup[-N]` | written by `todo reset` and `import --replace` | 0600 |
| `state/service-token.sha256` | SHA-256 of the service token (the integrator's credential) | 0600 |
| `state/cli-token` | the local CLI's token, plain text for the owner of the state dir | 0600 |
| `state/webhook-key` | HMAC key for event signatures, 32 random bytes hex | 0600 |
| `state/mimic-key` | Mimic's key | 0600 |
| `state/mcp-auth.json` (+ `.lock`) | MCP OAuth records | 0600 |
| `state/slack-pace.json`, `slack-prefilter.jsonl`, `slack-threads/inbox.json` | Slack pacing, shadow pre-filter log, thread cache | 0600 |
| `state/scout-failing/<source>.json` | consecutive judge failures per source | 0600 |
| `state/ntfy-log.jsonl`, `state/ntfy-cursor` | push log and verdict cursor | 0600 |
| `state/backups/` | sealed backups (default `backup.dir`) | 0700 |
| `state/logs/` | daemon logs | 0700 |
| `$VIGIE_CONFIG_DIR`, default `~/.config/vigie/` | config dir | 0700 |
| `config/vigie.json` | daemon settings (§2.1) | 0600 |
| `config/channels.json` | `whatsapp.chats`, `imessage.chats`, `slack.channels`, `ntfy.url`, `ntfy.topic` | 0600 |
| `config/mcp.json` | MCP servers (§2.3) | 0600 |

### 1.5 Database schema

`vigie.db`: SQLite, WAL, `foreign_keys=ON`, versioned by `user_version`. `crates/vigie-db/schema.sql` is step 1 and
`crates/vigie-db/src/migrations.rs` holds steps 2 to 8; a shipped step never changes. The schema has no workspace
key: there is one inbox.

| Table | Content |
|---|---|
| `todos` | `id` (§5), `text`, `title`, `source`, `state` ∈ new, postponed, in_progress, done, stale, ask, error, cancelled, noise; `level` ∈ CRITICAL, HIGH, MEDIUM, LOW, NONE; `postponed_until`, `note`, `recorded_by`, `old_id` (not unique), `seen_ts`, `state_ts`, `cited_ts`, `channel`, `commitment` ∈ 0, 1, 2, `due_ts`. Its rowid keys `todos_fts` |
| `todo_events` | the journal Undo reads: one line per state, note, level or postponement change; `source` ∈ main, sync |
| `todo_sources` | the messages a to-do cites: `channel`, `msg_id`, `permalink`, `sender`, `msg_ts`, `chat` |
| `todo_tickets` | links `(todo_id, workspace, slug)` to the host's tickets, `closed_ts` as the integrator last said (NULL = open) |
| `todo_followups` | a decision (yes/no), calendar change, commitment or done notice proposed with a to-do; states open, looking, ready, sending, done, failed, dismissed |
| `reply_drafts` | versioned reply drafts per cited message, with the owner's decision |
| `todos_fts` | FTS5 over title, text, id, senders, channels; kept true by triggers on `todos` and `todo_sources` |
| `scout_scans`, `scout_cursors`, `scout_seen` | per source: a row means the source is on, scan times; paging cursors; messages already judged |
| `scout_pauses` | reasons the scouts start nothing: `section`, `stopped` (§3.4). Scans start only while it is empty |
| `source_icons` | one image per source |
| `prompt_overrides` | the owner's edits of the three prompts |
| `settings` | `id`, `value`: the settings below |
| `id_seq` | the one id sequence |
| `schedules` | `name` (`scout-scan:<source>`, `notify-sync`, `vigie-backup`), `action`, `arg`, croner `schedule`, `tz`, `enabled`, `next_run`, `last_fire_ts`, `last_result` |
| `secrets` | sealed secrets, `(scope perso\|work, name)` (§2.2) |
| `outbox` | events to deliver: ULID `id`, `type`, `payload`, `coalesce_key`, `attempts`, `next_ts`, `delivered_ts`, `last_status`, `last_error`, `failed_ts` |
| `inbox_events` | ids of the integrator's events already applied |
| `generation` | a counter bumped by every to-do, source, link or follow-up write |
| `meta` | import provenance (§6.1) and migration reports |

Settings (`settings.id`): `scout.model`, `scout.fetch-limit`, `scout.slack-max-calls`,
`scout.backfill-days`; `scout.user-name`, the names the user goes by, comma-separated, the `scout-scan` prompt's
`{{ USER_NAME }}` (empty by default: the prompt then names no one); `scout.sources`, `scout.source.<s>` (a derived
switch, a `scout_scans` row), `scout.add`;
`scout.whatsapp`, `scout.imessage`, `scout.slack`, `scout.ntfy-url`, `scout.ntfy-topic` (edit `channels.json`, §2.4);
`models.default`, the fallback model; `replies.model`, for drafts and acknowledgements; `vocab.*` terms the texts
use; `prompt.<id>` for the three prompts. Rows keep their `set` argv (`config set --id … --value …`).

### 1.6 Scheduler

- Rows in `schedules`, ensured at boot (§1.2 step 3) and by `scout enable` / `disable`. Defaults, Europe/Paris:
  - gmail-perso `0 9,18 * * *`
  - gmail-work `0 */2 * * *`
  - slack, whatsapp, imessage `*/10 * * * *`
  - `notify-sync` `*/5 * * * *`
  - `vigie-backup` `30 3 * * *`
- Firing: a 1 s tick; a slot late by at most 12 h (`MISFIRE_GRACE`) fires once, an older one is skipped and the next
  computed; a running job is not started again.
- `scout.scan` checks, in order:
  1. the source is on;
  2. `scout_pauses` is empty;
  3. no scan started less than 3 h ago (`SCAN_STUCK_SECONDS`);
  4. the probe (`PROBE_MAX_CALLS` 3);
  5. the atomic `claim_scan`;
  6. then the scan task.
- `notify.sync` runs the verdict collector (`VIGIE_NOTIFY_SYNC` names an external collector instead); `vigie.backup`
  writes the daily sealed backup: `vigie-<date>.tar.age` in `backup.dir` (default `state/backups`), holding a
  consistent copy of `vigie.db`, the config files and the state files, sealed to `age.recipient`; the newest
  `backup.keep` stay.
- `POST /v1/schedules/{name}/run` fires one now; `enable` and `disable` set `enabled`. `POST /v1/backup` takes a
  backup now.

### 1.7 Model access

- **Model refs:** settings hold `provider/model[:effort]`. A setting write checks syntax, not the current provider
  catalog or authentication.
- **Mimic:** `POST {mimic.url}/v1/messages` with `authorization: Bearer <mimic-key>`,
  `anthropic-version: 2023-06-01` and JSON content type. `mimic.url` defaults to `http://localhost:8787`; the key is
  `state/mimic-key`. The wire strips `mimic/` and maps `:low|medium|high|xhigh|max` to `output_config.effort`.
- **OMP:** `POST /v1/responses` through the private Unix socket or exact-model stdio. The complete model ref is sent
  unchanged. OMP resolves the exact catalog entry, supported effort and provider authentication, without another model
  as fallback. See [the gateway contract](integration.md#omp-model-gateway).
- **Which model:**

  | Call | Model |
  |---|---|
  | scan judge, calendar order | `scout.model`, else `models.default`, else `mimic/auto` |
  | decision draft, refusal draft, done note, commitment acknowledgement, reply draft | `replies.model`, else `models.default`, else `mimic/auto` |

- **Output budget:** judge 32 000, drafts 8 000, acknowledgement 2 000, calendar turn 8 000. Messages uses `max_tokens`;
  Responses uses `max_output_tokens`.
- **JSON replies:** text blocks from either backend are joined and parsed by `json_reply` (one code fence allowed,
  else the closing JSON value). Bad JSON fails the call; the judge makes `JUDGE_RUNS` = 2 attempts. Refusals and
  output-limit stops fail before parsing.
- **Mimic retries** (inside one call, within its deadline): a transport error, 429, 500, 502, 503 or 529 is retried after
  2 s, then 8 s (3 attempts in all), honouring `retry-after` when the deadline allows. Any other 4xx fails at once.
- **Deadlines** (one per call, retries included): judge 300 s; drafts and acknowledgement 180 s; a
  calendar order (whole loop) 300 s. Connect timeout 5 s.
- **Health:** the `mimic` field in `GET /v1/health` probes the direct Mimic service, cached 60 s. It does not report OMP
  connectivity or credential status.
- **Errors** name the selected backend's failure in the scan report, follow-up's error, or API response.

- **The voice** of every reply, decision, refusal, done-note and acknowledgement draft is the user's voice setting in
  Overlord (Settings → Prompts → Voice), which Overlord sends as the string `voice` in the body of each draft request:
  `POST /v1/followups/{id}/draft` and `/accept`, and `POST /v1/verb` for `todo reply-draft`, `todo followup-draft`,
  `todo followup-accept`. It fills the `reply-draft` prompt's `{{ VOICE }}`. Vigie keeps no copy and no default: a
  draft request with no `voice` (or a blank one) is refused with a 409 `no voice was sent with this draft request…`
  before any model call, so a draft always goes through Overlord.

### 1.8 The calendar tool loop

1. `lookup` or `apply` stores the order token, then spawns `run_order` as a tokio task.
2. `run_order` opens an MCP session to the follow-up's server (`google-workspace` for calendar `work`,
   `google-perso` for `perso`), reads `tools/list` and keeps only `get_events` and `manage_event`. A server missing
   either fails the order: `<server> offers no <tool>`.
3. The selected model receives the `calendar-order` prompt (it restricts tools, `calendar_id`, `send_updates` and the
   marker); the two functions use the MCP `inputSchema`, with automatic tool choice.
4. Loop, at most 12 model turns, inside the 300 s deadline:
   - `tool_use` (Messages) or `function_call` (Responses): Vigie runs only the two allowed tools as MCP `tools/call`.
     Other names get "tool not allowed". Results are clipped to 20 000 characters. Continuation replays the preceding
     assistant output and the tool results (`tool_result` or `function_call_output`), without a gateway session.
   - A final text answer goes to `parse_report`, whose result `record_result` writes (ready with `current`, or done
     with `event_id` and link, or failed);
   - out of turns or time: failed, "the order ran out of turns" or "of time".
5. A `vigied` restart drops running orders. The follow-up stays `looking` or `sending`, shows stalled after 600 s
   (`STALL_SECONDS`) and can be sent again. The marker in the event description keeps a retried create from making a
   second event.

### 1.9 Channels and MCP client

- **MCP client:** Streamable HTTP. Servers come from `config/mcp.json` (§2.3). `!cmd` header values run on the
  machine Vigie runs on (`command_value`, `COMMAND_TIMEOUT`). An OAuth server's `Authorization` header is filled from
  `mcp-auth.json`.
- **Slack:** Slack's MCP server, `slack` in `mcp.json` (§2.3), logged in with MCP OAuth. Tools: `slack_search_public_and_private`
  (fetch: `filters` `after:<day>`, `after` the cursor second, `sort` timestamp, 20 a page, paged by the `cursor` its
  `pagination_info` names, bots read and dropped), `slack_read_user_profile` (the logged-in user's id; a handle for a
  mention that carries no name), `slack_read_thread` (a reply's thread count; a reply's conversation, paged),
  `slack_send_message` (a confirmed reply, in its thread), `slack_list_user_channels` (the settings allowlist). The
  tools answer Markdown inside one JSON object, which `channels::slack_mcp` parses. A parent's search result carries
  its `Reply count:`; only a reply costs a thread read. A `<@U…|name>` mention carries its name; a usergroup's members
  are not listed by any tool, so a group mention is never counted as the user's. 3 s pacing and the per-scan budget in
  `slack-pace.json` (reads only; a reply is not paced). A rate limit skips Slack until the next scan. A missing entry
  or login skips it with the login hint.
- **Gmail:** `search_gmail_messages`, `get_gmail_messages_content_batch`, `send_gmail_message` on `google-workspace` /
  `google-perso`.
- **WhatsApp:** `whatsapp_messages_list`, `whatsapp_send_text` on `whatsapp`.
- **iMessage:** `imessage_history`, `imessage_list_chats`, `imessage_send` on `imessage`. These two servers run on a
  Mac and may sit behind Cloudflare Access headers.

## 2. Configuration and credentials

### 2.1 `vigie.json`

```json
{
  "listen": "127.0.0.1:8790",
  "listen_public": false,
  "delivery": {
    "webhook": {
      "url": null,
      "timeout_seconds": 10,
      "retries": 20,
      "backoff": { "strategy": "exponential", "base_seconds": 1, "max_seconds": 300 }
    },
    "amqp": null,
    "sqs": null,
    "redis": null
  },
  "mimic": { "url": "http://localhost:8787" },
  "timezone": "Europe/Paris",
  "backup": { "dir": null, "keep": 14 },
  "age": { "recipient": "age1…", "identity": null }
}
```

- A key left out takes its default; an unknown key is refused. `vigie init` writes the defaults.
- `listen_public` allows a non-loopback `listen`.
- `delivery.webhook` is the webhook channel (§3.3; the keys are in [integration.md](integration.md#webhook-channel)).
  `url` null or empty switches it off. `delivery.amqp`, `delivery.sqs` and `delivery.redis` are the queue channels,
  off while null ([integration.md](integration.md#queue-channels)). The file is read at each delivery attempt.
- `age.recipient` defaults to a built-in key: set your own before sealing real secrets. `age.identity` defaults to
  `$SOPS_AGE_KEY_FILE`, else `~/.config/sops/age/keys.txt`.
- `backup.dir` null means `state/backups`; a relative one is under the state dir; `keep` is how many daily backups
  stay.
- Environment overrides (empty is unset): `VIGIE_LISTEN`, `VIGIE_WEBHOOK_URL`, `VIGIE_MIMIC_URL`.

### 2.2 Secrets

| Secret | Where | Sealed how |
|---|---|---|
| ntfy token `perso/NTFY_TOKEN` | `secrets` table | age X25519 to `age.recipient`, plaintext framed `vigie-secret/1\n<scope>\n<name>\n<value>` (opening also accepts the legacy frame of values sealed earlier or by the host). Read on each call; opening needs the identity file, never stored beside the db |
| `SCOUT_<SOURCE>_*` registry secrets | `secrets` table | same |
| WhatsApp / iMessage MCP headers | `config/mcp.json` as `!cmd` values (`!sops -d …`) | the command runs on the machine Vigie runs on |
| MCP OAuth tokens (Google, Slack) and the Slack app's client secret once logged in | `state/mcp-auth.json` | file mode 0600 |
| Slack app client secret | `config/mcp.json` `oauth.clientSecret` as a `!cmd` value (`!sops -d …`) | the command runs at login on the machine Vigie runs on; the login stores the secret in `mcp-auth.json` for refreshes |
| Mimic key | `state/mimic-key` | file mode 0600 |
| Service token (integrator → Vigie) | Vigie: `state/service-token.sha256`; the integrator stores the token | 32 random bytes, base64url; Vigie keeps only the hash and compares in constant time |
| Webhook key (signs both directions, §3.3, §3.4) | `state/webhook-key`; the integrator stores the same key | 32 random bytes, hex, 0600 |

- `vigie secret set <scope>/<name>` reads the value on stdin; `vigie secret list` prints names, hints (last 4
  characters from 20 characters on) and times, never values.
- No refusal and no log line names a value.

### 2.3 MCP servers and the Google login

`config/mcp.json`:

```json
{ "mcpServers": {
    "google-workspace": { "type": "http", "url": "<server url>", "oauth": {} },
    "google-perso":     { "type": "http", "url": "<server url>", "oauth": {} },
    "whatsapp":         { "type": "http", "url": "<server url>", "headers": { "Authorization": "!sops -d …" } },
    "imessage":         { "type": "http", "url": "<server url>", "headers": { "CF-Access-Client-Id": "!…" } },
    "slack":            { "type": "http", "url": "https://mcp.slack.com/mcp",
                          "oauth": { "clientId": "<Slack app>", "clientSecret": "!sops -d …", "scopes": ["search:read.public", …] } }
} }
```

- **The Google login is MCP OAuth to the Google MCP servers**, which own the Google OAuth and the quota. The flow:
  discovery, dynamic client registration as client name `Vigie`, PKCE S256, the `resource` parameter.
  1. `vigie mcp-auth login google-perso` asks `vigied` (`POST /v1/mcp-auth/login {server}`), which returns the
     authorize URL. The CLI opens it, or prints it when no browser is available (`--no-open` always prints).
  2. The redirect URI is `http://127.0.0.1:8790/v1/mcp-auth/callback`. Where the browser can reach it, `vigied`
     exchanges the code.
  3. Where it cannot (Vigie on a server), paste the address bar's URL into
     `vigie mcp-auth login google-perso --redirected '<url>'`, which posts the `code` and `state` to the same
     exchange; or open an SSH tunnel `-L 8790:127.0.0.1:8790` first.
  4. Refresh: `vigied` refreshes a token within 60 s of its expiry or after a refusal, holding the store's lock.
- `oauth.clientId` is honoured only when that client lists the redirect URI above; otherwise leave it out and Vigie
  registers its own client. `oauth.clientSecret` (a literal or a `!cmd`) goes with it, and `oauth.scopes` is what the
  login asks for (without it, the server's whole list).
- **Slack's server is the one that cannot register a client**: no dynamic client registration, so `slack` needs a Slack
  app (internal, or published in the Marketplace) with the MCP server switched on under Agents, the redirect URI above
  among its redirect URLs, and the user scopes of the tools Vigie calls (README, "Slack login"); a workspace admin may
  have to approve it. Its token endpoint takes the client secret in the request body (`client_secret_post`), kept as
  `authMethod` in the record so a refresh does the same; user tokens that do not rotate never expire. The rest is the
  Google flow: PKCE S256, the `resource` parameter, the same store and refresher, the same `status`.
- `vigie mcp-auth status` probes each server: `ok`, `login needed` or `unreachable`; a login refused for a redirect
  mismatch is named.
- The import (§6.1) copies the five servers from a host's `mcp.json`: `url` and `headers` kept; an `Authorization`
  header that is a command running the host's `mcp-auth token` dropped; `callbackPort` dropped, and `oauth.clientId`
  too except for `slack` (its client is the Slack app's); each server whose `clientId` went is named in the report.

### 2.4 Channel config

`config/channels.json` holds the WhatsApp and iMessage chats, the Slack channels and the ntfy URL and topic. It is
edited through the settings `scout.whatsapp`, `scout.imessage`, `scout.slack` (`+<channel>` or `-<channel>`),
`scout.ntfy-url` and `scout.ntfy-topic`. `GET /v1/allowlists/{source}` reads a source's list; a `channels.json`
that cannot be read is a 409.

### 2.5 Running on a Mac versus a server

| | Mac | Server |
|---|---|---|
| Service | `~/Library/LaunchAgents/com.spare-cycles.vigied.plist`, `KeepAlive` | `~/.config/systemd/user/vigied.service`, `Restart=always`; needs `loginctl enable-linger` |
| `listen` | `127.0.0.1:8790` | a private-network address `:8790`, `listen_public: true` |
| `delivery.webhook.url` | the receiver's loopback address | the receiver's address on the private network |
| `mimic.url` | `http://localhost:8787` | Mimic's address on the private network |
| WhatsApp / iMessage MCP | through Cloudflare Access | same |
| sops `!cmd` headers, age identity | the Mac's key file | the key file copied to the server (`~/.config/sops/age/keys.txt`, 0600) |
| Google logins | browser redirect to loopback | `--redirected` paste or SSH tunnel (§2.3) |

- Transport: plain HTTP on loopback or a private network. There is no TLS in `vigied`.
- `vigie init --service` writes the unit and prints the command that loads it (`launchctl bootstrap "gui/$(id -u)"
  <plist>`, `systemctl --user enable --now vigied`); it never runs one. The unit starts the `vigied` beside `vigie`;
  carries `VIGIE_STATE_DIR` and `VIGIE_CONFIG_DIR` only when they are not the defaults; on a Mac adds Homebrew's
  prefixes to `PATH` (for `!sops -d …` headers) and sends the daemon's stdout and stderr to
  `state/logs/vigied.launchd.log`. A second run rewrites the file only when its content would change.
- Moving to a server: stop `vigied`, copy the state dir and the config dir (and the age identity), set `listen`,
  `mimic.url` and the webhook url, redo the Google logins, start it. The integrator's outbox and Vigie's carry what
  happened in between.

## 3. The integrator contract

### 3.1 Conventions

[integration.md](integration.md) is normative for the integrator; this section is its summary.

- **Base:** `http://<listen>/v1`, JSON, UTF-8. `GET /v1/openapi.json` serves the OpenAPI 3.1 document, generated by
  utoipa from the handlers' types.
- **Auth:** every route except `/v1/health`, `/v1/mcp-auth/callback` and `/v1/openapi.json` needs
  `Authorization: Bearer <token>`, compared by SHA-256 in constant time; otherwise 401. Two tokens exist, neither with
  scopes: the service token (the integrator's) and the CLI token (`state/cli-token`), whose calls always run as
  caller `user`.
- **Caller:** every mutation and every `/v1/verb` call carries `Vigie-Caller`: `user`, `main@<workspace>`,
  `session:<name>@<workspace>` or `service`. The integrator applies its own access rules before calling; Vigie trusts
  the header, writes it into `recorded_by` where a write records its caller, and as a second line refuses a caller
  class a leaf never accepts.
- **Errors:** `{"error": "<text>"}`:

  | Status | Meaning |
  |---|---|
  | 400 | invalid input |
  | 401 | bad token, signature or timestamp |
  | 404 | not found |
  | 409 | refused, in words a person can read |
  | 413 | body over its cap (icons 512 KiB, a prompt's 512 KiB, an import bundle 1 GiB, others 64 KiB) |
  | 500 | internal |
  | 503 | unavailable: Mimic, a channel or an MCP server unreachable |

- **Viewer:** reads and link writes take `viewer=<workspace>`: `subjects` lists the slugs of the tickets linked in
  that workspace. Every to-do also carries `tickets: [{workspace, slug, closed}]`.

### 3.2 Routes

Paths are under `/v1`. Shapes are in `openapi.json`; the integrator's rules are in integration.md.

| Route | Purpose |
|---|---|
| `GET /todos`, `GET /todos/ids`, `GET /todos/generation`, `GET /todos/{id}` | the one list endpoint (filters, sort, keyset `cursor`, counts, summary), every matching id, the change counter, one to-do with its follow-ups (old ids resolve) |
| `POST /todos` | create `{title, text, source, recorded_by}` |
| `POST /todos/{id}/state`, `/level`, `/postpone`, `/undo`, `POST /todos/seen`, `POST /todos/bulk` | state (`ask` and `error` need a note), level, postpone window `1h\|1d\|1w\|1m\|forever`, undo the last change, mark seen, one action over 1–1000 ids |
| `POST /todos/{id}/link`, `/unlink`, `GET /links` | tie a to-do to a ticket `{workspace, slug, closed_ts}`; `open=1` lists the open links |
| `POST /todos/{id}/investigate` | the integrator opened ticket `{workspace, slug}` on it: the to-do goes `in_progress` (it is not linked) |
| `POST /followups/{id}/draft`, `/send`, `/accept`, `/lookup`, `/apply`, `/dismiss` | the follow-up flows: draft an answer, send it (or copy it where the channel cannot send), accept a commitment, look up and apply a calendar change (`notify` guests), dismiss |
| `GET /sources/icons`, `GET\|PUT\|DELETE /sources/{source}/icon` | source icons (PNG, JPEG or WebP, ≤ 512 KiB) |
| `GET /settings`, `PUT\|DELETE /settings/{id}`, `POST /settings/{id}/remove`, `GET /allowlists/{source}` | the settings of §1.5, in the CLI's own words; `remove` takes a scout source off the list |
| `GET\|PUT\|DELETE /prompts/{id}` | the three prompts (`reply-draft`, `scout-scan`, `calendar-order`): effective text, `default_sha`, `overridden` |
| `GET /scouts`, `GET /schedules`, `POST /schedules/{name}/run\|enable\|disable` | scout status and the schedule rows |
| `GET /ids/{id}` | what an id names: `[{kind: todo, id, old_id, title}]` (§5) |
| `POST /verb`, `GET /verbs` | run a CLI leaf `{argv, stdin?}` → `{code, stdout, stderr}`; the leaf catalogue |
| `POST /events` | events into Vigie (§3.4) |
| `GET /health` | no token: `{ok, version, now, db, scheduler, outbox: {pending, stuck, oldest_ts}, mimic, imported, omp_model_selectors?}` |
| `GET /outbox`, `POST /outbox/{id}/retry` | the undelivered events (`all=1`: the delivered too); put one back in line |
| `POST /backup` | a sealed backup now; the owner's alone |
| `POST /import` | import a host's snapshot bundle (§6); caller `user` or `service` |
| `POST /mcp-auth/login`, `GET /mcp-auth/callback`, `GET /mcp-auth/servers`, `POST /mcp-auth/logout` | the MCP logins (§2.3); the callback needs no token and checks `state` |
| `GET /openapi.json` | the OpenAPI document, no token |
| `POST /test/seed` | test seeds (§10.3); not in `openapi.json`; 404 unless `vigied` runs with `VIGIE_TEST_SEED=1` |

### 3.3 Delivery of events out of Vigie

- A row of `outbox` is written in the transaction of the change that causes it, so the change and its event commit
  together. Three events exist: `todo.closed`, `todos.changed`, `scan.report`. `todos.changed` is
  coalesced: a newer row replaces an undelivered older one and inherits its attempts, so a stream of writes never
  hammers a receiver that is down.
- The sender (one task) delivers the oldest due row, polling. It loads the channels at each attempt, so a
  `vigie.json` edit needs no restart. With no channel configured it deletes undelivered rows: nothing accumulates and
  nothing is an error.
- Delivery is at least once and unordered; every payload carries the state it announces; the id is the idempotency
  key.
- The webhook channel POSTs the message signed with `Vigie-Signature` (`v1=<hex HMAC-SHA256(webhook key,
  "<timestamp>.<id>." + raw body)>`) and retries by `delivery.webhook`: 2xx delivers; a 4xx other than 401, 408 and
  429 fails at once; anything else retries after the backoff until `retries` is spent. A failed row stays with
  `failed_ts` and `last_error`, counts in `outbox.stuck`, and `vigie outbox retry <id>` puts it back with fresh
  attempts. Delivered rows are kept 30 days.
- The queue channels (AMQP, SQS, Redis) are fire and forget: the sender hands a row to each configured one once,
  before its first webhook attempt, and sets `published_ts` (migration 6), so a webhook retry never republishes. With
  queues and no webhook, publishing is the row's delivery.
- Message, headers, backoff formulas and the queue channels: integration.md.

### 3.4 Events into Vigie

`POST /v1/events` takes the bearer token and the signature headers (`Vigie-Event-Id`, `Vigie-Timestamp`,
`Vigie-Signature`), signed with the same webhook key; the timestamp must be within 300 s (401 otherwise); a body
whose `id` differs from the header's is a 400. Each id is applied once (`inbox_events`); a repeat answers
`{ok: true, duplicate: true}`.

| Type | `data` | Effect |
|---|---|---|
| `ticket.opened` | `{workspace, slug, todo_ids}` | links each existing to-do (open) and runs the link sync; unknown ids come back in `skipped` |
| `ticket.closed` | `{workspace, slug, closed_ts}` | sets `closed_ts` on the matching links and runs the link sync |
| `scouts.paused` | `{reason: section\|stopped, paused}` | inserts or deletes the `scout_pauses` row; scans start only while none is held |
| `ping` | `{}` | recorded |

The link sync: a linked to-do is `in_progress` while any linked ticket is open and `done` once all are closed; a
to-do a person closed stays closed. An integrator repairs a lost `ticket.closed` by reading `GET /v1/links?open=1`
and sending the closes it finds.

## 5. Ids

- Ids are base64url numbers from one sequence (`id_seq`), shortest form, no padding, case-sensitive. No id starts
  with `-` or `_` (it would read as a CLI flag), so the allocator skips those numbers. Follow-ups and drafts have their
  own integer ids.
- A bare id is a to-do's in every to-do route and verb. `GET /v1/todos/{id}` and `GET /v1/ids/{id}` also resolve an
  `old_id` a to-do kept from an import; `GET /v1/ids/{id}` lists every to-do an id names, each led by
  its kind. An integrator that mixes ids from several systems qualifies them itself (`todo:<id>`); Vigie takes bare
  ids.
- An import sets `id_seq.last` to the source workspace's, so new ids stay short and never repeat an imported one.

## 6. Import

### 6.1 The import, table by table

**The bundle.** The host builds an import bundle and posts it to `POST /v1/import` (or an operator runs
`vigie import --bundle <file>`), so the import works the same with Vigie on a Mac or a server, and Vigie never reads
the host's files. A tar holding:
- `state.db`: a consistent snapshot of the host's database, never the live file;
- `mcp.json`: the host's MCP server entries;
- `scout.json`: the host's channel config;
- `state/`: the state files in the table below;
- `mimic-key`, plus `mimic.url` in `manifest.json`;
- `expected.json`: the 12 reference reads of §6.2, computed by the host's own query code on the snapshot, at the
  snapshot's time;
- `manifest.json`: the workspace W whose rows are imported, the snapshot's `user_version`, its SHA-256, `taken_ts`,
  the files' sizes.

The bundle holds sealed secrets, Mimic's key and private message text. It travels only over loopback or a private
network, is written 0600 when saved to a file, and is deleted by `vigie` once imported. A path outside the bundle's
names, a link, a device, or a size or hash that is not the manifest's is refused (400).

**Calls.** `POST /v1/import`, `application/x-tar`, streamed (at most 1 GiB), caller `user` or `service`:
- no query: import into `vigie.db`;
- `dry_run=1`: §6.2;
- `replace=1`: import into a database that is not empty, after a backup;
- `config_only=1` (`vigie import --config-only`): write only `config/mcp.json`, `state/mimic-key` and `vigie.json`'s
  `mimic.url`, no row; what the MCP logins need before a full import. Not with `dry_run` or `replace`.

**Source checks.**
- The schema is checked by shape, not by number: the import compares `PRAGMA table_info` of every source table in the
  table below with the columns it expects, and refuses (409) with the differing table and column.
- If any workspace other than W holds rows in a to-do or scout table, the import refuses and lists the counts per
  workspace and table; merging inboxes is out of scope.

**Run.**
- One `BEGIN IMMEDIATE` transaction on the running `vigied`; every check of §6.2 runs before the commit. Files are
  written after it. An integrator that does not want a scan to run beside the import holds a pause first
  (`scouts.paused`, §3.4); the report notes when none was held.
- **"Empty"** means no row in the imported tables (`todos`, `todo_events`, `todo_sources`,
  `todo_tickets`, `todo_followups`, `reply_drafts`, `scout_scans`, `scout_cursors`, `scout_seen`, `source_icons`,
  `prompt_overrides`, `secrets`) and no `meta.imported_ts`. `scout_pauses`, `inbox_events`, `outbox`, `generation`
  and the boot-ensured schedule rows do not count.
- Rows written into tables that already hold boot rows (`schedules`, `settings`) replace them by key.
- A non-empty database is refused (409) unless `replace=1`. Replace first writes `vigie.db.backup`, then clears the
  imported tables, `outbox`, `inbox_events`, `id_seq` and the import's `meta` keys; it keeps `scout_pauses`, the config
  files the bundle does not hold, and `mcp-auth.json`.
- Ends by writing `meta`: W, the source SHA-256, `user_version`, per-table counts, `imported_ts`; and bumps
  `generation`.

| Source (`state.db`, workspace W) | Vigie target | Rule |
|---|---|---|
| `todos` | `todos` | every column but `workspace`; `rowid` not kept (FTS rebuilt); state `delegating`, which Vigie does not have, arrives `in_progress` |
| `todo_events` | `todo_events` | every column but `workspace`; `id` kept, so the journal order holds; same state rule |
| `todo_proposals` | `todos` | each waiting proposal becomes a to-do under its id, as migration 7 records one (after the follow-ups, which a commitment the owner made is read from); skipped when a to-do already holds its id or its text (then its follow-ups are dropped). Recorded after the rest is copied and the reads below ran, before the integrity checks |
| `todo_sources` | `todo_sources` | every column but `workspace` |
| `todo_subjects` | `todo_tickets` | `workspace` = W, `slug` = `subject_slug`, `created_ts`; `closed_ts` = the snapshot's `subjects.closed_ts` for that slug (a missing subject counts as closed at import time) |
| `todo_followups` | `todo_followups` | every column but `workspace`; `id` kept. Rows in `looking` or `sending` keep their token and show stalled after 600 s (§1.8) |
| `reply_drafts` | `reply_drafts` | every column but `workspace`; `id` and `parent_id` kept |
| `todos_fts` | `todos_fts` | not copied: refilled from the imported `todos` and `todo_sources`; its row count must equal `todos`' |
| `scout_scans`, `scout_cursors`, `scout_seen`, `source_icons` | same names | every column but `workspace` |
| `prompt_overrides` (global) | `prompt_overrides` | rows whose `id` is one of the three prompts |
| `settings` (W) | `settings` | ids `scout.*` and `vocab.*`; `models.default` and `replies.model` from `workspaces.model` of W |
| `id_seq` (W) | `id_seq` | `last` = W's `last` |
| `crons` rows `scout-scan:*`, `notify-sync` (W), joined with `cron_schedule` on `job_id = '<W>#<name>'` | `schedules` | `name`, `schedule` (copied as is), `enabled`, `last_run_ts` → `last_fire_ts`, `last_result`; `next_run` from `cron_schedule.next_run`; `action` and `arg` from the name; `tz` Europe/Paris |
| `secrets` rows `perso/NTFY_TOKEN`, `*/SCOUT_*` (not the retired Slack user token) | `secrets` | every column copied as it is; nothing is opened (the host's legacy frame opens in Vigie, §2.2) |
| bundle `mcp.json` | `config/mcp.json` | as §2.3 says |
| bundle `scout.json` | `config/channels.json` | copied whole |
| bundle `state/`: `slack-pace.json`, `slack-prefilter.jsonl`, `slack-threads/`, `scout-failing/<W-key>~<source>.json`, `ntfy-log.jsonl`, `ntfy-cursor` | Vigie's state dir | copied; `slack-threads/<W-key>.json` becomes `slack-threads/inbox.json` (the other workspaces' files are left out); `scout-failing` files become `<source>.json` |
| bundle `mimic-key`, manifest `mimic.url` | `state/mimic-key`, `vigie.json` `mimic.url` | written unless `vigie.json` already sets a different `mimic.url` (the server case), which is kept with the key and reported |

**Not imported:** `mcp-auth.json` (Vigie's logins are its own, §2.3), the host's `pins`, `tasks`, `tickets`,
`workspaces` and audit rows.

**Printing.** The import prints counts and table names only, never row content (titles and message text are private).

### 6.2 The dry run

`POST /v1/import?dry_run=1` (or `vigie import --bundle <file> --dry-run`) imports into a temporary database, runs
the checks below, answers the report and deletes the temporary database. The answer is 200 only when every check
passes, else 409 with the same report. A real import runs the same checks before it commits.

- **Counts:** for each table in §6.1, the source count (W's rows) next to the imported count; they must be equal
  (`todos_fts` = `todos`, `todo_tickets` = `todo_subjects`, `schedules` = the matching `crons` rows;
  `todo_proposals`: written + skipped = the waiting proposals, a skipped one being already a to-do). The copied
  files are listed with their byte sizes.
- **Integrity** (run after the waiting proposals are recorded): `PRAGMA foreign_key_check` and `PRAGMA integrity_check`; every follow-up's `todo_id` exists in
  `todos`; `id_seq.last` ≥ the largest decoded id among to-dos.
- **Behaviour:** 12 Inbox reads, each at the snapshot's `taken_ts`, must equal what `expected.json` holds (`total`,
  `counts`, `summary` and the ordered ids of the first page): `default`; `band-needs`, `band-hand`, `band-later`,
  `band-closed`; `sort-title`; `q-1`, `q-2`, `q-3` (words taken from the source titles, never printed) and `q-all`;
  `commitment-made`; `source-slack`. They run before the waiting proposals are recorded, so they compare the host's own to-dos. The comparison never depends on the host's live inbox, which keeps moving.

## 7. Failure modes

| Failure | What happens | What the user sees | Recovery |
|---|---|---|---|
| **Vigie down** | the integrator's calls fail to connect or time out; its own events to Vigie wait in its outbox | the integrator reports Vigie unreachable | launchd/systemd restarts `vigied`; the integrator repairs links from `GET /v1/links?open=1` |
| **Receiver down or no receiver** | the event stays in the outbox and is retried by the backoff; with no channel configured, rows are discarded | `GET /v1/health` `outbox.pending` > 0; nothing else | the sender delivers on recovery; `todos.changed` coalesces to one event |
| **Event lost** (2xx never seen, the receiver crashed mid-request) | Vigie retries the same id | the receiver dedupes by id; an effect it applied before the crash is not repeated | none needed |
| **Permanent rejection** (4xx other than 401, 408, 429, e.g. a payload the receiver cannot parse after a version skew) or retries spent | the event is marked failed, kept with `last_error` | `outbox.stuck` > 0 in `GET /v1/health` and `vigie health`; `vigie outbox list` | fix the receiver; `vigie outbox retry <id>` |
| **Event lost integrator → Vigie** | the integrator retries its own outbox; for `ticket.closed`, also its link repair | link states catch up | none needed |
| **Duplicate events** (retry after timeout, replay) | both sides dedupe by id | nothing | none |
| **Clock skew** | a signed request older or newer than 300 s is 401; stored times are each side's own clock: to-do times are Vigie's, ticket times the integrator's | events refused while skew > 300 s; `vigie health` and `GET /v1/health` `now` show it | fix NTP; retries deliver |
| **Mimic down** | a scan batch is left un-acked; drafts and orders fail with the Mimic error | the scan's failure is logged; a follow-up shows its error | retried by the next scan; send again |
| **Google MCP login expired** | channel call refused | `needs a login: run vigie mcp-auth login <server>` | log in again |
| **Calendar order in flight when `vigied` restarts** | the task is dropped | the follow-up shows stalled after 600 s | send again; the marker prevents a second event |
| **Import refused or failed a check** | the transaction is undone; nothing is written (a dry run touches nothing of Vigie) | 409 with the report, counts and table names only | fix the source or use `replace=1`, which backs `vigie.db` up first |

## 10. Testing

### 10.1 Suites

Unit tests only (`AGENTS.md`, Tests): each exercises a function or module in-process, with no spawned binary, no
socket, no network and no real server. They sit inline at the end of a source file, or in a crate's `tests/` when they
need the fakes of `vigie-testkit`:

| Crate | Suites |
|---|---|
| `vigie-store` | to-do store, query, cursor, finding, links, reset, generation, sources, prompts |
| `vigie-scout` | scan, fetch, tracker, prefilter, schedule, scheduler, switch |
| `vigie-actions` | follow-ups, replies |
| `vigie-channels` | Slack over MCP, time, MCP, allowlists, secrets |
| `vigie-model` | Mimic client, JSON replies, the calendar loop |
| `vigie-hooks` | signing, outbox and sender, webhook channel, events in |
| `vigie-import` | the import and its dry run on fixture bundles |
| `vigie-notify` | ntfy, backup |
| `vigie-api` | routes (the router run in-process), verbs, gate, health, OpenAPI |
| `vigie`, `vigied` | the CLI's and the daemon's parsing, rendering and settings |

- HTTP is faked in-process: `vigie_core::http::mount_host` mounts a handler under a made-up host name that every
  `HttpClient` request to it reaches. `vigie-testkit` builds on it a fake Mimic that answers `POST /v1/messages` from a
  script, records requests and can answer `tool_use` turns; a webhook receiver that checks signatures and records
  events; an MCP server; a scripted HTTP service. Beside them: `FakeMcp`, fake channels, a sealed secret store, an
  auto-advancing clock.
- The import is tested on fixture bundles built from a fixture host database; a live snapshot's dry run is run by the
  operator.

### 10.2 Contract artefacts

A release (`v<version>`, the workspace's version) publishes three artefacts an integrator pins:
1. `openapi.json`: the document the routes generate (`just openapi`, `GET /v1/openapi.json`), checked by
   `vigie-api/tests/openapi.rs`. An integrator compares the response schemas it forwards or parses with it.
2. `verbs.json`: what `GET /v1/verbs` lists (`just verbs`, `vigie-api/tests/verbs.rs`): path, options, help and access
   of every leaf. An integrator that forwards leaves compares its own catalogue with it.
3. `hooks-vectors.json` (`crates/vigie-hooks/tests/hooks-vectors.json`): key, timestamp, id and body → signature, plus
   stale and tampered cases, for both directions. `vigie-hooks/tests/sign.rs` passes it; an integrator's signer and
   verifier must pass the same file.

### 10.3 Test seeds

`POST /v1/test/seed` takes `{todos: [{id, title, text, state, level, created_ts, state_ts, seen_ts, …}], events,
sources, links: [{todo_id, workspace, slug, closed}], scans, schedules, id_seq}` and writes them straight into
`vigie.db` (up to 16 MiB), so an integrator's end-to-end harness can start a real `vigied` on a temporary state dir
with `VIGIE_TEST_SEED=1`. The route is not in `openapi.json` and is 404 without the variable
(`vigie-api/tests/test_seed.rs`).

### 10.4 Gates

CI and `just gate` run `cargo fmt --check`, `cargo clippy --all-targets -D warnings`, the unit suite under
`cargo llvm-cov` (`just coverage`: product-code line coverage is held between 85% and 95%, a run under 85% fails) and
`cargo deny check`, and CI also generates the OpenAPI document and `verbs.json` (`just openapi`, `just verbs`); a
release attaches both with `hooks-vectors.json`, the archives (`vigie` and `vigied` per platform) and `SHA256SUMS`.
