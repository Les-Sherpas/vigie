# Integrating with Vigie

Vigie collects actionable content (to-dos) from the message stream, keeps each one's state current, and exposes it.
It does not act on a to-do: dispatching it to someone, handing it to a session or sending it in a person's name is the
integrator's job, done through the API below. The machine-readable contract is `GET /v1/openapi.json` (also the
`openapi.json` release asset, `just openapi`); this page gives the rules the schema cannot state.

## Calling the API

- Base: `http://<listen>/v1`, JSON, UTF-8.
- Auth: `Authorization: Bearer <service token>` (`vigie init` prints it once) on every route except `/v1/health`,
  `/v1/openapi.json` and `/v1/mcp-auth/callback`.
- Every mutation and every `/v1/verb` call names who acts in `Vigie-Caller`: `user` (the owner), `main@<workspace>`,
  `session:<name>@<workspace>` or `service` (the integrator itself). `loup`, the former value, is still accepted as `user`
  for one release. Vigie trusts it and writes it into `recorded_by`;
  the integrator applies its own access rules before calling.
- Drafts: `POST /v1/followups/{id}/draft`, `POST /v1/followups/{id}/accept` and `POST /v1/verb` for `todo reply-draft`,
  `todo followup-draft` and `todo followup-accept` carry the user's voice text as the string `voice` in their body. Vigie
  keeps no voice of its own: without a non-blank `voice` the draft is refused (409), before any model call.
- Errors: `{"error": "<text>"}` with 400 (bad input), 401 (token), 404, 409 (refused, in words a person can read),
  413 (body over its cap), 500, 503 (a dependency is unavailable).

## OMP model gateway

Settings `scout.model`, `replies.model` and `models.default` take exact catalog refs, such as
`openai-codex/gpt-6.1-terra:xhigh`. Catalog and credential availability is checked when the model runs, not when
saving the setting. The `mimic/` provider and `mimic/auto` default still use the existing Mimic URL and key.

`GET /v1/health` returns `omp_model_selectors: true` when the running Vigie supports these refs. If the field is
absent or false, offer only Mimic refs. This capability does not check whether OMP is reachable or authenticated.

For a paired deployment, set `VIGIE_OMP_SOCKET` to the absolute path of a private inference gateway Unix socket,
accessible to Vigie but not to unrelated clients. Vigie sends `POST /v1/responses`: a non-streaming JSON request
with `model` (unchanged ref), `input`, `max_output_tokens`, and, for calendar only, `tools` and
`tool_choice: "auto"`. Calendar tools are ordinary `get_events` and `manage_event` functions. Vigie runs them
locally and replays assistant output and `function_call_output` items as input to the next request.
Return a Responses JSON object or a non-2xx error with `{"error":{"message":"…"}}`. The gateway must resolve the exact
OMP ref, including its effort, without model fallback. No OMP credential files need to be mounted into Vigie.

Without that socket setting, non-Mimic calls require `omp auth-gateway stdio --exact-model` with Responses support
and a working provider configuration under the daemon's OMP profile. A socket failure never falls back to stdio
or Mimic.

For Codex calendar orders, use the Les Sherpas [OMP `19.8.6-spare.4` release](https://github.com/Les-Sherpas/homebrew-tap/releases/tag/omp-v19.8.6-spare.4)
or a build containing its [Responses replay fix](https://github.com/Les-Sherpas/oh-my-pi/pull/37), on either transport.
Earlier builds drop Codex reasoning items on the next tool turn. All turns of an order must use the same OMP profile
and its writable, persistent cache, even when each turn starts a new gateway process.

## Reading to-dos

`GET /v1/todos` is the one list endpoint; every screen of to-dos is built from it, with no logic on the integrator's side.

| Parameter | Meaning |
|---|---|
| `band` | comma list of `needs`, `hand`, `later`, `closed` (default: every band) |
| `age` | comma list of `today`, `week`, `month`, `older`: how old the cited message is |
| `source`, `level`, `state`, `commitment` | comma lists; one dimension's values are ORed, dimensions ANDed |
| `q` | words, matched as prefixes over titles, texts, senders and channels |
| `sort` | comma list of `level`, `state`, `age`, `source`, `title`, `-` for descending; default `level,-age`. An open to-do with a due commitment always comes first, soonest due first; `id` breaks ties |
| `limit` | 0–200, default 50; 0 returns only `total`, `counts` and `summary` |
| `cursor` | the `next_cursor` of the previous page: the page starts right after that page's last row |
| `offset` | rows to skip (page jumps); not allowed together with `cursor` |
| `viewer` | the workspace whose ticket slugs `subjects` lists |

The answer is `{items, total, counts, summary, next_cursor}`:
- `items`: the page, each to-do with its `followups`.
- `total`: rows the filters match, every page.
- `counts`: per dimension, how many rows each value would match under every other filter (what a filter menu shows).
- `summary`: every band's total and the unseen to-dos in `needs`, unfiltered (a badge).
- `next_cursor`: an opaque string, or null on the last page. A cursor is bound to the `sort` and the filters it was
  read with; reusing it with others answers 400. Reading by cursor never repeats or skips a row whose sort keys did
  not change between two pages, whatever was added or removed meanwhile.

Other reads: `GET /v1/todos/{id}` (old ids resolve), `GET /v1/todos/ids` (every id the filters match, for "select
all"), `GET /v1/todos/generation` (a counter bumped by every to-do write: poll it, or take `todos.changed`).

## Operations

- `GET /v1/health` (no token): `{ok, version, now, db, scheduler, outbox: {pending, stuck, oldest_ts}, mimic, imported, omp_model_selectors?}`.
- `GET /v1/outbox` (`all=1` adds the delivered events), `POST /v1/outbox/{id}/retry`: the undelivered and failed
  events, and one put back in line.
- `POST /v1/backup`: a sealed backup now (caller `user`).
- `POST /v1/import`: import a host's snapshot bundle (`application/x-tar`; `dry_run=1`, `replace=1`), caller `user` or
  `service`.

## Changing to-dos

| Route | Effect |
|---|---|
| `POST /v1/todos` | create `{title, text, source, recorded_by}` |
| `POST /v1/todos/{id}/state` | `{state, note?}`; states `new`, `in_progress`, `ask`, `error`, `done`, `stale`, `cancelled`, `noise` (`ask` and `error` need a note); `postponed` is set by `postpone` |
| `POST /v1/todos/{id}/level`, `/postpone`, `/undo`, `POST /v1/todos/seen` | level, postpone window, undo the last change, mark seen |
| `POST /v1/todos/bulk` | `{action: state\|level\|postpone\|undo, ids (1–1000), …}`, one result per id in order |
| `POST /v1/todos/{id}/link`, `/unlink`, `GET /v1/links` | tie a to-do to a ticket `{workspace, slug, closed_ts}` of the integrator |
| `POST /v1/todos/{id}/investigate` | the integrator opened ticket `{workspace, slug}` on it: the to-do goes `in_progress` |

A to-do with links follows them: `in_progress` while any linked ticket is open, `done` once all are closed (a to-do a
person closed stays closed). To act on a to-do (delegate it, hand it off), the integrator does the work itself and
records it: `in_progress` with a note while it runs, then `done` or `error` with a note, or a link to the ticket that
carries it.

## Events into Vigie

`POST /v1/events`, the bearer token plus the signature headers of [Signing](#signing); each `id` is applied once
(a repeat answers `{ok: true, duplicate: true}`).

| Type | `data` | Effect |
|---|---|---|
| `ticket.opened` | `{workspace, slug, todo_ids}` | links each to-do (open) and runs the link sync |
| `ticket.closed` | `{workspace, slug, closed_ts}` | closes the matching links and runs the link sync |
| `scouts.paused` | `{reason: section\|stopped, paused}` | holds or lifts a pause; scans start only while none is held |
| `ping` | `{}` | recorded, nothing else |

## Events out of Vigie: delivery

Vigie writes one outbox row per event in the transaction of the change that causes it, and delivers it through the
channels `vigie.json` configures under `delivery`. Each channel is optional and independent. With no channel
configured nothing is delivered, nothing accumulates and nothing is an error.

### The message

Every channel carries the same JSON body:

```json
{"id": "01JEXAMPLEULID0000000000000", "type": "todo.closed", "ts": 1796000000.5, "data": {"todo_id": "B7", "state": "done", "ts": 1796000000.5}}
```

- `id`: a ULID, the idempotency key. Delivery is at least once: dedupe by `id`.
- `ts`: when the change committed, unix seconds.
- Order is not guaranteed; every payload carries the state it announces.

| `type` | `data` | When |
|---|---|---|
| `todo.closed` | `{todo_id, state, ts}`, `state` one of `done`, `cancelled`, `noise`, `stale` | a to-do moved to a closed state |
| `todos.changed` | `{generation}` | any to-do write; coalesced: an undelivered one is replaced by the newer one |
| `scan.report` | `{source, text}` | a scan found CRITICAL or HIGH items: `<N> urgent`, then one line each; a source's first scan adds the time it read from |

### Webhook channel

```json
{
  "delivery": {
    "webhook": {
      "url": "http://127.0.0.1:7380/hooks/vigie",
      "timeout_seconds": 10,
      "retries": 20,
      "backoff": {"strategy": "exponential", "base_seconds": 1, "max_seconds": 300}
    }
  }
}
```

| Key | Default | Meaning |
|---|---|---|
| `url` | null | where each event is POSTed; null (or empty) switches the channel off. `VIGIE_WEBHOOK_URL` overrides it |
| `timeout_seconds` | 10 | how long one attempt waits for an answer |
| `retries` | 20 | attempts after the first before the event is marked failed; 0 tries once |
| `backoff.strategy` | `exponential` | `fixed`, `exponential` or `exponential_jitter` |
| `backoff.base_seconds` | 1 | the first wait (`fixed`: every wait) |
| `backoff.max_seconds` | 300 | the longest wait |

The wait before retry `n` (1 for the first retry) is `base` for `fixed`, `min(max, base · 2^(n−1))` for
`exponential`, and a uniform draw between 0 and that for `exponential_jitter` ("full jitter").

Each attempt is `POST <url>` with the message as body and these headers:

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `Vigie-Event-Id` | the message's `id` |
| `Vigie-Timestamp` | unix seconds of this attempt |
| `Vigie-Signature` | `v1=<hex HMAC-SHA256(webhook key, "<timestamp>.<id>." + raw body)>` |
| `Vigie-Delivery-Attempt` | 1 for the first attempt, then 2, 3 … |

The receiver's answer decides what follows:
- 2xx: delivered.
- 4xx other than 401, 408 and 429: rejected for good; the event is marked failed at once.
- Anything else, or no answer: retried after the backoff; once `retries` retries are spent, the event is marked failed.

A failed event is kept with its last error: `GET /v1/health` counts it in `outbox.stuck`, `vigie outbox list` (and
`GET /v1/outbox`) shows it with `failed_ts`, and `vigie outbox retry <id>` puts it back in line with fresh attempts.
Delivered events are kept 30 days. The config is read at each attempt: an edit needs no restart.

### Signing

The webhook key is the 32 bytes `state/webhook-key` holds in hex; `vigie init` prints it once. A receiver checks the
signature in constant time and that `|now − Vigie-Timestamp| ≤ 300 s`. `crates/vigie-hooks/tests/hooks-vectors.json`
pins test vectors for both directions.

### Queue channels

RabbitMQ (AMQP 0-9-1), SQS-compatible queues and Redis carry the same message, fire and forget: each event is handed to
every configured queue channel once, before its first webhook attempt; a failure is logged and never retried, and a
retried webhook never republishes. Vigie only publishes: subscribers create and own their queues, exchanges and
consumer groups. Each channel is off while its key is null (the default).

```json
{
  "delivery": {
    "amqp": {"url": "amqp://user:pass@rabbit:5672/%2f", "exchange": "vigie", "routing_key": "vigie.{type}", "timeout_seconds": 10},
    "sqs": {"queue_url": "https://sqs.eu-west-3.amazonaws.com/123456789012/vigie", "region": "eu-west-3", "timeout_seconds": 10},
    "redis": {"url": "redis://:pass@redis:6379/0", "mode": "stream", "key": "vigie:events", "timeout_seconds": 10}
  }
}
```

| Channel | What one event becomes |
|---|---|
| `amqp` | a persistent message published to `exchange` (default `vigie`; empty is the default exchange) with routing key `routing_key`, `{type}` replaced by the event type (default `vigie.{type}`: bind `vigie.#` to a topic exchange); properties `content_type: application/json`, `message_id` = `id`, `type` = `type`. Vigie waits for the broker's confirm. It never declares the exchange: a missing one fails the publish |
| `sqs` | `SendMessage` to `queue_url`, signed with AWS Signature V4 for `region` from the daemon's `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN`; message attributes `vigie_id`, `vigie_type`; a `.fifo` queue gets `MessageGroupId` `vigie` and `MessageDeduplicationId` = `id` |
| `redis` | `mode` `stream` (default): `XADD key * id <id> type <type> body <message>`; `list`: `RPUSH key <message>`; `pubsub`: `PUBLISH key <message>` (only subscribers connected at that moment receive it). `rediss://` is not supported |

With queue channels and no webhook, an event counts as delivered once it was handed to the queues.
