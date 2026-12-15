# Vigie's gates (spec §10.4), the same commands CI runs.

default:
    @just --list

[doc("Every gate: format, clippy, the unit suite under coverage (85-95%), cargo deny")]
gate: check coverage deny

[doc("cargo fmt --check, then clippy -D warnings over the whole workspace")]
check:
    cargo fmt --all --check
    cargo clippy --locked --workspace --all-targets -- -D warnings

[doc("The unit suite, without coverage")]
test:
    cargo test --locked --workspace

[doc("The unit suite under cargo llvm-cov: product-code line coverage, per crate; fails under 85%, notes above 95% (AGENTS.md, Tests)")]
coverage:
    mkdir -p target/llvm-cov
    cargo llvm-cov --locked --workspace --lcov --output-path target/llvm-cov/lcov.info --ignore-filename-regex 'crates/vigie-testkit/'
    python3 scripts/coverage-gate.py target/llvm-cov/lcov.info 85 95

[doc("RustSec advisories, licenses, bans and sources (deny.toml)")]
deny:
    cargo deny check

[doc("Write the OpenAPI document the routes generate to target/openapi.json (an artefact the release ships; the in-process openapi unit test writes it)")]
openapi:
    VIGIE_OPENAPI_OUT="{{justfile_directory()}}/target/openapi.json" cargo test --locked -p vigie-api --test openapi

[doc("Write the verbs GET /v1/verbs lists to target/verbs.json")]
verbs:
    VIGIE_VERBS_OUT="{{justfile_directory()}}/target/verbs.json" cargo test --locked -p vigie-api --test verbs
