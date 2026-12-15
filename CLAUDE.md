@AGENTS.md

## Claude Code Quick Reference

See `AGENTS.md` (imported above) for the full verification gate (`make verify`), PR standards, and repository invariants.

### Workspace Structure
- `oracle/` — Core Axum service (`price_loop.rs`, `keeper_loop.rs`, `state.rs`, `api/`).
- `shared/config/` — Per-token `TokenConfig` schema and validation.
- `oracle/tests/` — Integration tests (do **not** create a root `tests/` folder).
- `docs/` — Architecture, `ENVIRONMENT.md`, `KEEPER_STATE_MACHINE.md`, and `RUNBOOK.md`.

### Key Commands
- `make verify` — Mandatory pre-commit/pre-PR gate (`fmt-check`, `clippy` with `-Dwarnings`, `test`, `release`).
- `cargo run --bin oracle` — Run the service locally (requires `.env` from `.env.example`).
