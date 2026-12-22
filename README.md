# vigie

Vigie collects to-dos. Its scouts read Slack, Gmail, WhatsApp and iMessage, judge what they find with a model through
Mimic or OMP, and keep each finding as a to-do with its follow-ups in one SQLite database. It exposes them through an
HTTP API and delivers signed events to an integrator; it never acts on a to-do itself. The design is
[docs/design.md](docs/design.md) (section numbers § below point into it); the contract an integrator codes against is
[docs/integration.md](docs/integration.md).

Two binaries: `vigied`, the daemon (HTTP API on `127.0.0.1:8790`, scheduler, event outbox), and `vigie`, the CLI
(`init`, the `todo|scout|notify|notify-sync` verbs, `import`, `secret`, `mcp-auth`, `health`, `outbox`, `backup`).

## Install

A release carries one archive per platform (`vigie-aarch64-apple-darwin.tar.gz`, `vigie-x86_64-unknown-linux-gnu.tar.gz`,
`vigie-aarch64-unknown-linux-gnu.tar.gz`; the Linux ones need glibc 2.36 or later),
each holding `vigie` and `vigied`, plus `SHA256SUMS` and the contract artefacts `openapi.json`, `verbs.json` and
`hooks-vectors.json` (§10.2).

```sh
gh release download v0.3.1 -R Les-Sherpas/vigie -p 'vigie-aarch64-apple-darwin.tar.gz' -p SHA256SUMS
grep ' vigie-aarch64-apple-darwin.tar.gz$' SHA256SUMS | shasum -a 256 -c    # Linux: vigie-<arch>-unknown-linux-gnu.tar.gz, sha256sum -c
mkdir -p ~/.local/bin && tar -C ~/.local/bin -xzf vigie-aarch64-apple-darwin.tar.gz
```

Keep `vigie` and `vigied` in the same directory: `vigie init --service` starts the `vigied` beside it. From a checkout:
`cargo build --release`, then use `target/release/`.

## `vigie init`

```sh
vigie init --service
```

`vigie init` creates the state dir (`~/.local/state/vigie`, or `$VIGIE_STATE_DIR`) and the config dir
(`~/.config/vigie`, or `$VIGIE_CONFIG_DIR`), both 0700, with `vigie.json`, `vigie.db`, the service token, the CLI token
and the webhook key (§1.4). It prints the service token and the webhook key once, for the integrator: the token
authenticates its API calls, the key signs events in both directions. Vigie keeps only the service token's hash. A
second `vigie init` refuses and replaces nothing.

- `--service` writes the unit that keeps `vigied` running (§2.5):
  - macOS: `~/Library/LaunchAgents/com.spare-cycles.vigied.plist`, `KeepAlive`;
  - elsewhere: `~/.config/systemd/user/vigied.service`, `Restart=always` (a server also needs `loginctl enable-linger`).

  It prints the command that loads the unit (`launchctl bootstrap "gui/$(id -u)" <plist>`, or
  `systemctl --user enable --now vigied`) and runs nothing itself. On an install that exists, `vigie init --service`
  only writes the unit, and a second run changes nothing unless the unit's content would.

The scouts run as soon as `vigied` does; a source scans only once `vigie scout enable <source>` has switched it on and
the channels' logins and secrets below are in place.

## Configuration

| File or variable | Content |
|---|---|
| `config/vigie.json` | `listen` (default `127.0.0.1:8790`), `listen_public` (default false: a non-loopback `listen` is refused without it), `delivery.webhook` (`url`, `timeout_seconds` 10, `retries` 20, `backoff` {`strategy` `exponential`, `base_seconds` 1, `max_seconds` 300}), `mimic.url` (default `http://localhost:8787`), `timezone` (`Europe/Paris`), `backup` (`dir`, `keep` 14), `age` (`recipient`, `identity`) (§2.1). Unknown keys are refused. |
| `VIGIE_LISTEN`, `VIGIE_WEBHOOK_URL`, `VIGIE_MIMIC_URL` | override `listen`, `delivery.webhook.url` and `mimic.url`. |
| `config/channels.json` | WhatsApp and iMessage chats, Slack channels, the ntfy URL and topic (§2.4), edited through the `scout.*` settings. |
| `config/mcp.json` | The MCP servers: `slack`, `google-workspace`, `google-perso`, `whatsapp`, `imessage` (§2.3). Headers and `oauth.clientSecret` may be `!cmd` values, run on the machine Vigie runs on (`!sops -d …`). |
| `state/mimic-key` | Mimic's key, 0600. |
| `VIGIE_URL`, `VIGIE_TOKEN` | where the CLI finds `vigied` (else `listen`) and its token (else `state/cli-token`). |

Events leave Vigie through the webhook channel only when `delivery.webhook.url` is set; otherwise nothing is delivered
and nothing accumulates (§3.3, [docs/integration.md](docs/integration.md#events-out-of-vigie-delivery)).

Secrets (the ntfy token, the scouts' registry secrets) are sealed to `age.recipient`; set your
own recipient before sealing real ones. The identity that opens them is `age.identity`, else `$SOPS_AGE_KEY_FILE`, else
`~/.config/sops/age/keys.txt` (§2.2).

```sh
vigie secret set perso/NTFY_TOKEN                # the value is read on stdin, never in argv
vigie secret list                                # names, hints and times, never a value
```

## Choosing models

Set `scout.model` for scans and calendar orders, `replies.model` for drafts, and `models.default` for either when its
own setting is empty. The default remains `mimic/auto`. Model refs use `provider/model` with an optional effort,
for example `openai-codex/gpt-6.1-terra:xhigh` when that model and effort are available in OMP.

`mimic/` models keep using `mimic.url` and the existing Mimic key. Other models require either a private
`VIGIE_OMP_SOCKET` or `omp auth-gateway stdio --exact-model` on the daemon's `PATH`, with the provider configured and
authenticated in that daemon account's OMP profile (for example via OMP's `/login` for Codex). No provider token belongs
in Vigie. See the [gateway contract](docs/integration.md#omp-model-gateway) for paired deployments and the required
OMP build for Codex calendar orders.

## On a Mac, then on a server

| | Mac | Server |
|---|---|---|
| `listen` | `127.0.0.1:8790` | a private-network address, `listen_public: true` |
| `delivery.webhook.url` | the receiver's loopback address | the receiver's private-network address |
| `mimic.url` | `http://localhost:8787` | Mimic's private-network address |
| Google and Slack logins | the browser lands on the loopback redirect | `--redirected` paste, or an SSH tunnel |

Moving: stop `vigied`, copy the state dir and the config dir (and the age identity), set the URLs above, redo the Google
and Slack logins, start it on the server, point the integrator at the new address. There is no TLS in `vigied`: loopback or a
private network only.

## Slack login

Slack is read through Slack's own MCP server, `https://mcp.slack.com/mcp`, logged in with MCP OAuth like the Google
servers (§2.3). Unlike them it takes no dynamic client registration, so it needs a Slack app of your own:

1. At <https://api.slack.com/apps> create an app (internal, in your workspace). Under **Agents**, switch on the
   **Slack Model Context Protocol (MCP) Server**.
2. Under **OAuth & Permissions**, add the redirect URL `http://127.0.0.1:8790/v1/mcp-auth/callback` and these **user**
   token scopes: `search:read.public`, `search:read.private`, `search:read.mpim`, `search:read.im`, `channels:history`,
   `groups:history`, `mpim:history`, `im:history`, `channels:read`, `groups:read`, `mpim:read`, `im:read`,
   `users:read`, `users:read.email`, `chat:write` (the last one only sends your confirmed replies). A workspace admin
   may have to approve the app and its MCP access.
3. Add the entry to `config/mcp.json`, the client secret as a `!cmd` so it never sits in the file:

```json
"slack": { "type": "http", "url": "https://mcp.slack.com/mcp",
           "oauth": { "clientId": "<the app's client ID>", "clientSecret": "!sops -d slack-client-secret.enc",
                      "scopes": ["search:read.public", "search:read.private", "search:read.mpim", "search:read.im",
                                 "channels:history", "groups:history", "mpim:history", "im:history",
                                 "channels:read", "groups:read", "mpim:read", "im:read",
                                 "users:read", "users:read.email", "chat:write"] } }
```

4. `vigie mcp-auth login slack`, then approve in the browser. `vigie mcp-auth status` reports `slack` as `ok`, `login
   needed` or `unreachable`; until the login is done the Slack scout is skipped with `slack: … needs a login`, and
   no direct-API fallback exists.

Coming from the Web API reader: delete the old token (`vigie secret delete perso/SCOUT_SLACK_USER_TOKEN`); `channels.json`'s
`slack.channels` and the `scout.slack-max-calls` setting are unchanged.

## Google login

Vigie's Google logins are MCP OAuth to the Google MCP servers (§2.3).

```sh
vigie mcp-auth login google-perso     # prints the authorization URL (and opens it at a terminal)
vigie mcp-auth login google-workspace
vigie mcp-auth status                 # ok, login needed or unreachable
```

The redirect is `http://127.0.0.1:8790/v1/mcp-auth/callback`. When the browser cannot reach it (Vigie on a server),
paste the address its failed redirect left in the address bar:
`vigie mcp-auth login google-perso --redirected '<url>'`, or open `ssh -L 8790:127.0.0.1:8790 <server>` first.

## Backup

`vigied` writes a sealed backup daily and `vigie backup` writes one now: `vigie-<date>.tar.age` in `backup.dir` (default
`state/backups`), the newest `backup.keep` (14) kept. It holds a consistent copy of `vigie.db`, the config files and the
state files, sealed to `age.recipient`. Restore with the age identity:

```sh
age -d -i ~/.config/sops/age/keys.txt state/backups/vigie-2026-12-06.tar.age | tar -x
```

## Import a host's snapshot

A host application that already holds to-dos exports a bundle (a tar: a snapshot of its database, its MCP and channel
config, Mimic's key, the reference reads and a manifest); Vigie imports it and never reads the host's files (§6.1).

```sh
vigie import --bundle bundle.tar --config-only  # only config/mcp.json, state/mimic-key, mimic.url; deletes the bundle
vigie import --bundle bundle.tar --dry-run      # counts, integrity and the 12 Inbox reads, changing nothing
vigie import --bundle bundle.tar                # imports, then deletes the bundle
vigie import --bundle bundle.tar --replace      # into a database that is not empty: backs up vigie.db first
```

A fresh `vigie init` writes neither `config/mcp.json` nor `state/mimic-key`: `--config-only` writes them from the
bundle so the Google logins can be done before the import itself. The import refuses a non-empty database without
`--replace`, and a snapshot that holds rows of more than one workspace (§6.1, §6.2).

## Development

```sh
just gate      # the gates CI runs: fmt, clippy, the unit suite under coverage, cargo deny
just test      # the unit suite
just coverage  # product-code line coverage (policy: 85% to 95%; CI fails under 85%)
just openapi   # target/openapi.json
just verbs     # target/verbs.json
```

The suite is unit tests only: nothing spawns a binary, listens on a socket or reaches a network. `AGENTS.md` has the
rules.

CI runs `just gate`'s checks plus `just openapi` and `just verbs` on GitHub Actions (`.github/workflows/ci.yml`) for
every pull request and every push to `main`, one check per gate (`ci / fmt`, `ci / clippy`, `ci / coverage`,
`ci / deny`, `ci / openapi-and-verbs`). The OpenAPI document and `verbs.json` come from `just openapi` / `just verbs`,
or from the release.

Tagging `v<version>` (the Cargo workspace's version) publishes the archives and the artefacts above through
`.github/workflows/release.yml`: `linux` builds both Linux archives and the three JSON files, `macos` the macOS
archive, `assemble` writes `SHA256SUMS` and checks the asset list, and `publish` (the `release` environment,
which waits for a maintainer's approval) creates the release with the workflow's own token and attests every
asset's build provenance (`gh attestation verify <asset> --repo Les-Sherpas/vigie`). Running the workflow by
hand (`workflow_dispatch`), or a pull request that changes it, builds everything and publishes nothing.
