# Documentation index

| File | What it is |
| --- | --- |
| [ENVIRONMENT.md](ENVIRONMENT.md) | The single reference for every environment variable the service reads; checked against the code in CI. |
| [RUNBOOK.md](RUNBOOK.md) | Operator runbook: symptoms, diagnosis and remediation for recurring failure modes. |
| [DISASTER_RECOVERY.md](DISASTER_RECOVERY.md) | Disaster recovery procedure: restore after outage, full rebuild, what is/isn't backed up. |
| [KEEPER_STATE_MACHINE.md](KEEPER_STATE_MACHINE.md) | The keeper's per-key failure state machine, with constants named as in the code. |
| [ADDING_A_PRICE_SOURCE.md](ADDING_A_PRICE_SOURCE.md) | How to plug a new market-data provider into the price loop. |
| [branch-protection.md](branch-protection.md) | Intended branch-protection settings for `main`. **Not currently applied** — see the note at the top of the file. |
| [RISK_MECHANICS.md](RISK_MECHANICS.md) | Design reference for the external liquidation/ADL/insurance-fund contracts. Nothing in it is implemented in this service. |
| [REWRITE_PLAN.md](REWRITE_PLAN.md) | Historical: the plan for the Axum/Tokio rewrite now on `main` (formerly `plan.md` at the repo root). Not a specification. |
| [ORACLE_UPDATE_IMPLEMENTATION_PLAN.md](ORACLE_UPDATE_IMPLEMENTATION_PLAN.md) | Historical: plan for the retired Cloudflare Worker design. Not a specification. |

Plan documents carry a `Status:` line at the top (`implemented`, `superseded by …`
or `abandoned`, with the date it was last reviewed). Read anything marked
historical as background only — what shipped is recorded in
[CHANGELOG.md](../CHANGELOG.md) and the code.

Code-level constants that the docs refer to (for example the 0.5 XLM `BASE_RESERVE_PER_ENTRY_STROOPS` assumption used by the keeper balance checks) are documented in-place in `oracle/src/keeper.rs`.
