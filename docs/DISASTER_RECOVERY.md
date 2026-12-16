# Disaster Recovery

Operator procedure for restoring the so4-oracle service after a total or
partial outage. For recurring failure modes see [RUNBOOK.md](RUNBOOK.md).

## Scope and constraints

- **Single instance only.** Keeper state (`in_flight_keys`, freeze/execution
  failure counters, blacklist) lives in process memory. Never run two replicas;
  a second instance races the first on the same pending work.
- **No durable state in the service.** Prices, failures, and blacklist entries
  are lost on restart. On-chain state (oracle contract prices, pending
  orders/deposits/withdrawals) is the source of truth.
- **Secrets are never in tracked manifests.** Keeper keys and `ADMIN_API_TOKEN`
  live only in the platform secret store (Fly secrets / Railway sealed
  variables) or `/opt/oracle/.env` (systemd, mode 0600).

## What to have ready before an incident

1. Access to the deploy platform (Fly.io, Railway, or the host running systemd).
2. Keeper credentials (`KEEPER_PRIVATE_KEY`, `KEEPER_SECRET_KEY`,
   `KEEPER_ACCOUNT_ID`) stored in a secrets manager — not in git.
3. The non-secret config for the target network (contract IDs,
   `STELLAR_NETWORK`, `STELLAR_RPC_URL`) — see
   [ENVIRONMENT.md](ENVIRONMENT.md) and `.env.example`.
4. A funded keeper account (above `MIN_KEEPER_BALANCE_XLM`).

## Recovery procedure

### 1. Confirm the outage

- `GET /health` — process liveness.
- `GET /ready` — RPC reachability and keeper funding (admin routes need
  `ADMIN_API_TOKEN` for `/oracle/status`, `/keeper/status`, `/metrics`).
- Platform dashboard / `systemctl status oracle` for restart loops.

### 2. Restore the service

Pick the platform that was in use.

**Fly.io**

```sh
fly secrets list                      # confirm secrets still present
fly logs
fly restart                           # or: fly deploy for a new image
```

If the Machine was destroyed, redeploy from the repo with secrets already set
(see README.md → Deployment → Fly.io). Set `auto_stop_machines = false` is
already in `fly.toml`; do not raise `fly scale count` above 1.

**Railway**

```sh
railway logs
railway restart
```

Secrets (keeper keys, `ADMIN_API_TOKEN`) must remain **Sealed** variables.
Redeploy with `railway up` if the service was deleted.

**systemd**

```sh
sudo systemctl status oracle
sudo systemctl reset-failed oracle
sudo systemctl start oracle
```

The unit allows 50 restarts per 5 minutes; `reset-failed` clears the limit
after a crash loop. `/opt/oracle/.env` must exist, be mode 0600, and be owned
by `oracle:oracle`.

### 3. Verify recovery

- `GET /health` returns `{"status":"ok",...}`.
- `GET /ready` returns 200 (not 503). A `503` right after start is expected
  until the first price fetch succeeds.
- `GET /oracle/status` (admin) shows recent cycle timestamps and fresh
  `last_full_submission`.
- `GET /keeper/balance` (admin) shows the keeper funded and above the minimum.
- `GET /metrics` (admin) — `oracle_build_info` identifies the running deploy.

### 4. Post-recovery checks

- **Blacklist / in-flight state is empty after a restart.** Frozen orders may
  re-enter the keeper loop. Review `GET /keeper/status` and
  `GET /oracle/failed-submissions` and re-freeze or clear keys as needed
  (`DELETE /keeper/blacklist/{key}`).
- **Sequence gaps** after a crash mid-submission can cause `tx_bad_seq`; see
  RUNBOOK.md. The keeper re-fetches account sequence each submission.
- **Prices** are re-fetched every `PRICE_LOOP_MS`; no manual re-seed is needed.

## Full rebuild from scratch

If the deployment, secrets, and config are all lost:

1. Provision a new host / Fly app / Railway service (one instance).
2. Set secrets: `KEEPER_PRIVATE_KEY`, `KEEPER_SECRET_KEY`, `ADMIN_API_TOKEN`,
   optional `PYTH_API_KEY`.
3. Set non-secret env (see `fly.toml` / `railway.json` templates and
   [ENVIRONMENT.md](ENVIRONMENT.md)): network, contract IDs,
   `KEEPER_ACCOUNT_ID`, loop intervals, fees. Replace every `YOUR_…`
   placeholder — the process exits at boot on an unedited manifest.
4. Deploy the Docker image (`Dockerfile`) or build the release binary
   (`cargo build --release --bin oracle`).
5. Fund the keeper account and verify with the steps in §3.

## Backup and restore

| What | Where | Recovery |
| --- | --- | --- |
| Keeper signing keys | Secrets manager / `.env` (0600) | Restore from secrets backup; rotate if leaked |
| `ADMIN_API_TOKEN` | Secrets manager | Generate a new one (`openssl rand -hex 32`) |
| Token / price-feed config | `PRICE_FEED_CONFIG` env or `config/tokens.json` in git | Restore from git |
| Runtime prices, failures, blacklist | Process memory | None — recreated on restart |
| On-chain prices and pending work | Soroban contracts | Authoritative; service re-reads on start |

## Related

- [RUNBOOK.md](RUNBOOK.md) — recurring failure modes
- [ENVIRONMENT.md](ENVIRONMENT.md) — every variable
- [KEEPER_STATE_MACHINE.md](KEEPER_STATE_MACHINE.md) — freeze/blacklist rules
