# CLAUDE.md

@AGENTS.md

## Project Overview

so4-oracle is a single Rust binary (Axum + Tokio) that runs a price-fetching loop,
a keeper-execution loop, and an HTTP API for the SO4.market Soroban oracle.
See [README.md](README.md) for architecture and deployment, and
[docs/ENVIRONMENT.md](docs/ENVIRONMENT.md) for every environment variable.

## Quick Reference

- **Binary**: `oracle` (crate at `oracle/`, shared token schema at `shared/config/`)
- **Loops**: `price_loop` (~1s) fetches and submits prices; `keeper_loop` (~1.5s)
  polls pending work and executes/freezes on-chain
- **Config**: `Config::from_env()` reads env vars verbatim (near-misses are silently
  ignored and the process exits). Token list comes from `PRICE_FEED_CONFIG` or the
  embedded `config/tokens.json`
- **Single instance only**: keeper state (`in_flight_keys`, failure counters) is
  in-process only — never scale to 2+ replicas
- **Admin auth**: admin endpoints require `ADMIN_API_TOKEN` (503 when unset)

## Verification

`make verify` must pass before any commit (fmt-check, clippy, test, release).
CI sets `RUSTFLAGS="-Dwarnings"` — a warning is a build failure there.

## Key Docs

| Doc | Purpose |
| --- | --- |
| [docs/ENVIRONMENT.md](docs/ENVIRONMENT.md) | Every env var (CI-checked against code) |
| [docs/RUNBOOK.md](docs/RUNBOOK.md) | Operator runbook: symptoms → diagnosis → remediation |
| [docs/DISASTER_RECOVERY.md](docs/DISASTER_RECOVERY.md) | Disaster recovery procedure |
| [docs/KEEPER_STATE_MACHINE.md](docs/KEEPER_STATE_MACHINE.md) | Keeper failure state machine |
| [docs/README.md](docs/README.md) | Index of everything under `docs/` |
