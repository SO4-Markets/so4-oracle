# Autonomous Agent Directives

Read and execute these instructions strictly before committing code or opening a pull request.

## 1. Project Orientation
- **Binary**: This is an Axum service running the price loop, the keeper loop, and the HTTP API.
- **Workspace Layout**: Core logic lives in `oracle/`, and shared configuration is in `shared/config/`. `shared/config` holds the per-token `TokenConfig` schema and its token-list checks; `oracle::config` holds environment parsing and oracle-specific token checks. A new per-token field goes in `shared/config`, a new env var in `oracle::config` (#1460; see the crate doc in `shared/config/src/lib.rs`).
- **Tests**: Unit tests live in `#[cfg(test)]` modules inside `oracle/src/` (e.g. `oracle/src/chain/tests.rs`) and in `shared/config/src/lib.rs`. Integration tests live in `oracle/tests/`. **Never** create or use a root `tests/` directory—the root `Cargo.toml` is a virtual manifest (`[workspace]` with no `[package]`), so Cargo builds no test target from it and silently ignores a root `tests/`. If `shared/config` ever needs an integration test it goes in `shared/config/tests/`, never the root.
- **Docs**: `docs/KEEPER_STATE_MACHINE.md` documents the keeper failure state machine (constant names match the code); `docs/RUNBOOK.md` is the operator runbook.

## 2. The Verification Gate (Non-Negotiable)
`make verify` MUST exit 0 before any git commit is made, and again before a PR is opened or updated.

The gate is defined once, in the `Makefile`, and CI's `rustfmt`, `clippy`, `cargo test` and `release build` jobs call the same targets, so the flags cannot drift between this file, the `Makefile` and CI. `make verify` runs `fmt-check`, `clippy`, `test` and `release`; see the `Makefile` for the exact commands.

If the `Dockerfile` or dependencies changed, you must also run `make docker`.

**Explicit Rules:**
- A local `cargo build` passing locally is not sufficient. CI sets `RUSTFLAGS="-Dwarnings"`, so a warning is a build failure there. Always reproduce with the flag set.
- **Never** silence a lint with `#[allow(...)]` to get through the gate. Resolve the underlying cause or state in the PR why the allow is correct.
- **Never** commit with failing or ignored tests. `#[ignore]` requires a linked issue.
- If CI fails after a push, fix forward in the same PR. Do not merge on a red pipeline.

## 3. PR Standards
- Use Conventional Commits matching the existing history (`feat:`, `fix:`, `test(scope):`).
- One logical change per PR.
- Use imperative, present-tense titles.
- The PR body must cover: what changed, why, how it was verified (pasted command output), and the linked issue.
- Every PR states which of the gate commands were run and their results. No PR is opened for work that has not been run.
- Every PR that changes behaviour, configuration or deployment adds an entry under `[Unreleased]` in `CHANGELOG.md` (#1435).

## 4. Repository-Specific Traps
- **Environment Variables**: Read verbatim by `Config::from_env()`. A near-miss like `ORDER_HANDLER_CONTRACT_ID` is silently ignored and the process exits.
- **Tokens Config**: `config/tokens.json` is embedded via `include_str!` at compile time and must exist in the Docker builder stage before `cargo build`.
- **Panics**: `[profile.release]` sets `panic = "unwind"` so `CatchPanicLayer` and the main task recovery paths can contain panics. The keeper loop must still never panic—errors are recorded and the loop continues.
- **MSRV**: The workspace's `[workspace.package] rust-version` field (and the `env.MSRV` variable in CI) encode the real MSRV. The Dockerfile is a consumer of that version, not the source of truth. Do not bump dependencies without checking it.
- **Admin Routes**: Admin endpoints authenticate via the `AdminAuth` extractor (`oracle/src/api/mod.rs`). New admin routes must take it.
- **Single Instance Only**: Double-submission prevention and failure/blacklist counters (`oracle/src/state.rs`) are plain in-process `Mutex`-guarded maps, not shared across processes. This service must never be scaled to 2+ replicas — a second instance races the first on the same pending work with no coordination. See the "Deployment" section of README.md.

## 5. Secrets and Safety
- **Never** commit `.env`, keeper secret keys, or admin tokens. (`.dev.vars` was the old Wrangler secrets file; the live file is `.env`, read by `dotenvy`.)
- `SecretString` exists so keys do not land in logs—never `Debug`-print a config value that holds one.
- **Never** point tests or examples at mainnet RPC.