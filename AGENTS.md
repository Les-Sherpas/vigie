# Vigie: instructions for agents

Rust workspace (`crates/*`), the design in `docs/design.md`, the integrator's contract in `docs/integration.md`.

## Commands

| Command | What it does |
|---|---|
| `just check` | `cargo fmt --check` and `cargo clippy -D warnings` over the workspace (pedantic; lint strictness is never lowered) |
| `just test` | the unit suite, `cargo test --locked --workspace` |
| `just coverage` | the unit suite under `cargo llvm-cov`: product-code line coverage per crate, fails under 85% |
| `just deny` | `cargo deny check` |
| `just gate` | `check`, `coverage`, `deny`: what CI runs (GitHub Actions, `.github/workflows/ci.yml`; the release: `.github/workflows/release.yml`) |
| `just openapi`, `just verbs` | write `target/openapi.json` and `target/verbs.json` (the release's artefacts) |

## Tests

**Unit tests are the ONLY allowed tests for now.** No integration, e2e, golden, bench, wall-time-budget or
snapshot-against-binary tests may be added, in any crate, under any name.

A unit test exercises one function or module in-process:

- no spawned binary or child process (not `vigie`, not `vigied`, not `sh`);
- no socket, no network, no real server, no container, no broker;
- an in-memory SQLite (`vigie_db::testdb()`) or a temp dir/file is fine.

How the usual collaborators are faked, with nothing listening anywhere:

- HTTP: `vigie_core::http::mount_host(name, host)` mounts an in-process `InProcessHost` under a made-up host name
  that every `HttpClient` request to it reaches. `vigie-testkit` has the fakes built on it: `mimic::FakeMimic` (the
  model), `webhook::Recorder` (a signing receiver), `channels::Fake` (a scripted HTTP service),
  `fake_mcp::FakeMcpServer`, `slack::FakeSlack` (Slack's MCP tools, answering the Markdown the real ones do), `mount_unique`,
  `dead_url`. Production code never mounts a host.
- The API: its router runs in-process (`crates/vigie-api/tests/support`), never behind a port.
- Time: inject a clock (`FixedClock`, `FakeClock`, `AutoClock`); a test never sleeps to wait for a deadline.
- Commands: `FakeExec`, never `RealExec`.

Code that cannot be exercised without a process or a socket (`vigied`'s boot, the raw AMQP and Redis clients, the real
OAuth dance) stays uncovered: do not add an integration test for it, and do not bend the code to fake it.

A new test pins behaviour a consumer sees (an answer, a stored state, an error text, a retry time), is deterministic
and isolated, and is named after that behaviour. No tautologies, no wiring tests, no tests of constants.

Tests live next to the code: an inline `#[cfg(test)] mod tests` at the END of the source file (closing `}` in column
0), or `crates/<crate>/tests/*.rs` when the test needs `vigie-testkit` (a crate's inline tests cannot use it: the
testkit depends on the crate).

## Coverage

Product-code line coverage is held at about 90%, between 85% and 95%, AT ALL TIMES: a change that lands under 85% is
a defect. `just coverage` measures it and CI gates on it (a run under 85% fails).

- Counted: every file under `crates/*/src`. Not counted: `crates/vigie-testkit` and every `#[cfg(test)]` item, so a
  test never counts toward its own coverage (`scripts/coverage-gate.py` applies this; it needs `cargo-llvm-cov`).
- A change that adds product code adds the unit tests that keep the total in the band. A change that removes tested
  code removes its tests with it.
- Over 95%: say so in the pull request. Never pad tests, nor delete tests, to bring the number down.
- Below 85%: write tests that catch real bugs; do not chase the number with tests that assert nothing.

## Code

- Written for the next agent that opens it cold: one specific name per concept (grep finds its definition and every
  use), data through arguments and return values, no reflection or stringly dispatch, invariants enforced by types.
- `unsafe` is forbidden; non-test code has no `unwrap`, `expect`, `panic!`, slice indexing or `as` casts that the
  lints warn on.
