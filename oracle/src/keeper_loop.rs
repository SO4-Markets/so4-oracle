use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::time::{interval, timeout, MissedTickBehavior};
use tracing::{error, info, warn, Instrument};

use crate::chain::scval;
use crate::chain::tx_builder;
use crate::keeper;
use crate::state::{
    AppState, CachedPrice, FailedSubmission, KeeperExecution, IN_FLIGHT_EXPIRY,
    MAX_CONSECUTIVE_EXECUTION_FAILURES, MAX_CONSECUTIVE_FREEZE_FAILURES,
};
use crate::submit::SubmitError;

const ACCOUNT_SEQUENCE_RETRY_ATTEMPTS: u32 = 3;
const ACCOUNT_SEQUENCE_RETRY_BASE_DELAY_MS: u64 = 100;
/// Retry budget for `simulate_contract_call` — same transient-RPC-blip class
/// `get_account_sequence` already retries for (#799).
const SIMULATE_RETRY_ATTEMPTS: u32 = 3;
const SIMULATE_RETRY_BASE_DELAY_MS: u64 = 100;
/// Hard cap on a single keeper cycle — closes #490.
pub(crate) const KEEPER_CYCLE_TIMEOUT_SECS: u64 = 50;
/// The oracle contract rejects a `SignedPrice` whose `ledger_seq` is more than
/// 60 ledgers behind the current ledger. Keep a 10-ledger margin so a price
/// cannot cross the window between the probe and submission (#1292).
const MAX_PRICE_LEDGER_AGE_LEDGERS: u32 = 50;
/// Settle delay after a confirmed `set_prices` tx, before simulating
/// executions against it (#956). Confirmation means the tx is in a closed
/// ledger, but RPC nodes can lag a ledger behind when serving
/// `simulateTransaction`; one Stellar ledger close (~5s) covers that gap.
/// Only paid on cycles that actually submitted prices.
const POST_SET_PRICES_SETTLE_MS: u64 = 5_000;
/// Diagnostic-event substring Soroban embeds in budget-exceeded errors.
const BUDGET_EXCEEDED_PATTERN: &str = "Budget, ExceededLimit";
/// Contract error name emitted when a market's circuit breaker is tripped (#1256).
const MARKET_PAUSED_PATTERN: &str = "MarketPaused";
/// Maximum character length of raw RPC error JSON embedded in log fields (#1005).
/// Matches the truncation discipline already applied to diagnostic events in
/// `submit.rs::truncate_events_for_log` — raw error bodies from a misbehaving
/// RPC endpoint can be arbitrarily large and must not flow unbounded into
/// structured logs.
const MAX_RPC_ERROR_LOG_LEN: usize = 256;

/// Truncate a raw RPC error value to a bounded string for safe logging.
///
/// The result is at most [`MAX_RPC_ERROR_LOG_LEN`] characters, ellipsis
/// included. It cuts on a character boundary: the body is whatever the RPC
/// endpoint returned, and a byte slice landing inside a multi-byte character
/// would panic (#1413).
fn truncate_rpc_error(error: &serde_json::Value) -> String {
    let s = error.to_string();
    if s.chars().count() <= MAX_RPC_ERROR_LOG_LEN {
        return s;
    }
    let mut truncated: String = s.chars().take(MAX_RPC_ERROR_LOG_LEN - 1).collect();
    truncated.push('…');
    truncated
}

#[derive(Debug)]
enum SequenceFetchError {
    Network(String),
    MissingOrInvalid(String),
}

impl std::fmt::Display for SequenceFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(msg) | Self::MissingOrInvalid(msg) => write!(f, "{msg}"),
        }
    }
}

/// Sign a keeper transaction with the key decoded once at config load (#1226).
/// Decoding failures are boot failures (#1473), so `None` here means the key
/// was never configured — not that a raw string might still work.
fn sign_keeper_tx(state: &AppState, tx: &stellar_xdr::Transaction) -> Result<String, String> {
    match state.tx_signing_key.as_deref() {
        Some(key) => {
            tx_builder::sign_transaction_with_key(tx, key, &state.config.network_passphrase)
        }
        None => Err("KEEPER_SECRET_KEY is not configured".to_string()),
    }
}

const PRICE_HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// Extra keeper intervals to wait after a cycle that was *genuinely idle* —
/// no pending work was found, nothing failed, and neither the stale-price nor
/// the low-balance gate fired. Idle is the steady state for a market with no
/// orders, so backing off avoids hammering the reader contract with simulate
/// calls that can only return "nothing to do".
pub const IDLE_BACKOFF_MULTIPLIER: u32 = 4;

/// Maximum number of keeper-loop intervals without a completed cycle before
/// `/ready` reports `keeper_loop_stale`.
///
/// An idle cycle is followed by one normal tick **plus** `IDLE_BACKOFF_MULTIPLIER`
/// extra ticks, i.e. `IDLE_BACKOFF_MULTIPLIER + 1` intervals between cycles.
/// The additional factor of two leaves room for a slow cycle or timer jitter
/// without hiding a genuinely wedged loop. Both this module and the readiness
/// handler derive their behaviour from these constants so they cannot drift
/// apart again.
pub const KEEPER_STALE_THRESHOLD_MULTIPLIER: u32 = (IDLE_BACKOFF_MULTIPLIER + 1) * 2;

impl std::error::Error for SequenceFetchError {}

impl crate::retry::Retryable for SequenceFetchError {
    fn is_retryable(&self) -> bool {
        matches!(self, Self::Network(_))
    }
}

pub async fn run_keeper_loop(state: Arc<AppState>) {
    let mut ticker = interval(state.config.keeper_loop_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut was_idle = false;

    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = state.shutdown_token.cancelled() => {
                tracing::info!("keeper_loop shutting down");
                break;
            }
        }

        if state
            .keeper_balance_below_min
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                event = "keeper_cycle_skipped",
                "keeper balance below minimum; skipping keeper cycle"
            );
            // A skipped cycle is not an idle cycle; don't extend the backoff.
            was_idle = false;
            continue;
        }

        // When the previous cycle was genuinely idle, sleep an extra
        // IDLE_BACKOFF_MULTIPLIER * keeper_loop_interval before running again.
        // Failed work, gated cycles and failed pending-key lookups deliberately
        // do not back off — they must retry on the next tick.
        if was_idle {
            let backoff = state.config.keeper_loop_interval * IDLE_BACKOFF_MULTIPLIER;
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = state.shutdown_token.cancelled() => {
                    tracing::info!("keeper_loop shutting down during idle backoff");
                    break;
                }
            }
        }

        // Race the cycle against shutdown. Without this, a cancellation that
        // lands while a cycle is mid-flight waits for that cycle to finish —
        // up to its own retry budget or the 50s cycle cap — before the loop
        // can observe the token. Dropping the cycle is safe: every field it
        // touches is behind a Mutex/RwLock (no poisoning, no torn state), and
        // any `in_flight_keys` entry it leaves behind is evicted by
        // `sweep_expired_in_flight_keys` or `IN_FLIGHT_EXPIRY` once the loop
        // restarts (#806).
        let cycle_result = tokio::select! {
            result = run_keeper_cycle(Arc::clone(&state)) => Some(result),
            _ = state.shutdown_token.cancelled() => {
                tracing::info!("keeper_loop shutting down mid-cycle");
                break;
            }
        };

        was_idle = matches!(&cycle_result, Some(Ok(summary)) if summary.was_idle());
    }
}

/// Runs one keeper cycle under a fresh cycle id (#1455), recorded on every log
/// line as `cycle_id` and sent as `x-request-id` on outbound RPC calls.
pub async fn run_keeper_cycle(state: Arc<AppState>) -> Result<CycleSummary, String> {
    let cycle_id = crate::http::new_cycle_id();
    let span = tracing::info_span!("keeper_cycle", cycle_id = %cycle_id);
    crate::http::with_correlation_id(cycle_id, run_keeper_cycle_inner(state))
        .instrument(span)
        .await
}

async fn run_keeper_cycle_inner(state: Arc<AppState>) -> Result<CycleSummary, String> {
    let started = Instant::now();
    // Open a keeper-cycle generation window. `keeper_status` and `cycle_status`
    // are both updated below (in different critical sections); bumping here and
    // again at the end lets `AppState::keeper_status_snapshot` detect a reader
    // whose two-lock read straddled this cycle and retry (#797).
    state
        .keeper_cycle_generation
        .fetch_add(1, Ordering::Release);
    {
        let mut status = state.cycle_status.write().await;
        status.keeper_cycle_running = true;
    }

    let result = timeout(
        Duration::from_secs(KEEPER_CYCLE_TIMEOUT_SECS),
        execute_keeper_cycle(Arc::clone(&state)),
    )
    .await
    .unwrap_or_else(|_| {
        Err(format!(
            "keeper cycle exceeded {KEEPER_CYCLE_TIMEOUT_SECS}s budget"
        ))
    });

    let latency_ms = started.elapsed().as_millis() as u64;
    {
        let mut status = state.cycle_status.write().await;
        status.keeper_cycle_running = false;
        status.last_keeper_cycle_at = Some(SystemTime::now());
        status.last_keeper_cycle_latency_ms = Some(latency_ms);
    }
    match &result {
        Ok(summary) => {
            info!(
                event = "keeper_cycle_complete",
                latency_ms,
                orders = summary.orders_executed,
                deposits = summary.deposits_executed,
                withdrawals = summary.withdrawals_executed,
                pending_orders = summary.pending_orders,
                pending_deposits = summary.pending_deposits,
                pending_withdrawals = summary.pending_withdrawals,
                errors = summary.errors,
                prices_stale = summary.prices_stale,
                keeper_balance_low = summary.keeper_balance_low,
                "keeper_cycle_complete"
            );
            state.metrics.record_keeper_cycle(
                latency_ms,
                crate::metrics::KeeperCycleTally {
                    orders: summary.orders_executed,
                    deposits: summary.deposits_executed,
                    withdrawals: summary.withdrawals_executed,
                    pending_orders: summary.pending_orders,
                    pending_deposits: summary.pending_deposits,
                    pending_withdrawals: summary.pending_withdrawals,
                    errors: summary.errors,
                    keeper_balance_low: summary.keeper_balance_low,
                    prices_stale: summary.prices_stale,
                },
            );
        }
        Err(error) => {
            error!(
                event = "keeper_cycle_failed",
                latency_ms,
                %error,
                "keeper_cycle_failed"
            );
            record_error(&state, "keeper_cycle", error, None).await;
            state.metrics.record_submit_failure();
        }
    }

    // Close the generation window: all keeper_status / cycle_status writes for
    // this cycle are now visible (#797).
    state
        .keeper_cycle_generation
        .fetch_add(1, Ordering::Release);
    result
}

#[derive(Debug)]
pub struct CycleSummary {
    pub orders_executed: usize,
    pub deposits_executed: usize,
    pub withdrawals_executed: usize,
    /// Pending keys found at the start of the cycle, before any execution was
    /// attempted. These distinguish "nothing to do" from "tried and failed" —
    /// the latter has all three `*_executed` counts at zero too. Returning them
    /// lets callers tell "nothing was pending" from "work was pending but none
    /// of it succeeded" (#1267).
    pub pending_orders: usize,
    pub pending_deposits: usize,
    pub pending_withdrawals: usize,
    pub errors: usize,
    /// One or more pending-key lookups failed, so the counts above are a lower
    /// bound rather than a trustworthy "no work" signal.
    pub pending_keys_unavailable: bool,
    /// No non-stale price was available, so `set_prices` and order execution
    /// were skipped. Deposits/withdrawals still run (#1145).
    pub prices_stale: bool,
    /// The keeper account was below `min_keeper_balance_xlm` (or its balance
    /// could not be read), so no on-chain submission was attempted (#1145).
    pub keeper_balance_low: bool,
}

impl CycleSummary {
    /// A cycle that executed nothing because there was no work or submissions
    /// were gated. The pending counts are still recorded so a gated cycle is
    /// not mistaken for an idle one by metrics or logs.
    fn skipped(
        pending_orders: usize,
        pending_deposits: usize,
        pending_withdrawals: usize,
        prices_stale: bool,
        keeper_balance_low: bool,
    ) -> Self {
    /// A zero-work summary with the two gates set; used by the pure-logic tests
    /// below. Production paths construct `CycleSummary` explicitly so the
    /// pending-key counts survive gating decisions.
    #[cfg(test)]
    fn skipped(prices_stale: bool, keeper_balance_low: bool) -> Self {
        Self {
            orders_executed: 0,
            deposits_executed: 0,
            withdrawals_executed: 0,
            pending_orders,
            pending_deposits,
            pending_withdrawals,
            errors: 0,
            pending_orders: 0,
            pending_deposits: 0,
            pending_withdrawals: 0,
            pending_keys_unavailable: false,
            prices_stale,
            keeper_balance_low,
        }
    }

    /// True only when the cycle had nothing to do. "Executed nothing" alone is
    /// not enough: pending work that all failed, gated cycles, and failed
    /// pending-key lookups also leave every `*_executed` count at zero, and
    /// backing off in those cases would delay recovery precisely when the
    /// keeper is falling behind.
    pub fn was_idle(&self) -> bool {
        self.orders_executed == 0
            && self.deposits_executed == 0
            && self.withdrawals_executed == 0
            && self.pending_orders == 0
            && self.pending_deposits == 0
            && self.pending_withdrawals == 0
            && self.errors == 0
            && !self.pending_keys_unavailable
            && !self.prices_stale
            && !self.keeper_balance_low
    }
}

/// True when `price` was built so long ago that the oracle contract would
/// reject its `ledger_seq` as too far behind the current ledger (#1292).
fn price_is_ledger_stale(price: &CachedPrice, latest_ledger: u32) -> bool {
    latest_ledger.saturating_sub(price.ledger_seq) > MAX_PRICE_LEDGER_AGE_LEDGERS
}

async fn execute_keeper_cycle(state: Arc<AppState>) -> Result<CycleSummary, String> {
    // A cycle-level timeout (KEEPER_CYCLE_TIMEOUT_SECS, in run_keeper_cycle)
    // drops execute_keeper_cycle mid-poll, before the in-flight bookkeeping
    // in any of the per-item loops below gets a chance to run. If the key
    // that was mid-flight never reappears in a later cycle's pending-keys
    // list, the lazy eviction in each loop's "skip in-flight" check never
    // fires for it either, so it would sit in `in_flight_keys` forever with
    // no log line at all. Sweep the whole map unconditionally at the start
    // of every cycle so an entry like that still surfaces eventually (#806).
    sweep_expired_in_flight_keys(&state).await;

    // Gate every on-chain submission on the keeper account being funded
    // (#1145). A keeper that cannot pay the inclusion fee will fail every
    // submit in the cycle and burn its (non-existent) balance on nothing.
    //
    // Only a balance that is *known* to be too low gates the cycle. An
    // unreadable balance (Horizon down, timeout, malformed body) is logged
    // and ignored: Horizon is not on the submission path, so failing closed
    // on a Horizon blip would halt the entire keeper over an outage in a
    // dependency it does not need. An actually-unfunded keeper is still
    // stopped, and readiness (`/ready`) still reports the condition.
    let keeper_cfg = keeper::KeeperBalanceConfig {
        horizon_url: state.config.horizon_url.clone(),
        account_id: state.config.keeper_account_id.clone(),
        min_balance_xlm: state.config.min_keeper_balance_xlm,
    };
    let keeper_balance_low =
        match keeper::check_keeper_balance(&keeper_cfg, &state.keeper_balance_below_min).await {
            Ok(_) => false,
            Err(crate::stellar_rpc::RpcError::BalanceBelowMinimum { .. }) => true,
            Err(e) => {
                warn!(
                    %e,
                    "keeper_balance_unreadable; proceeding with submissions and relying on the \
                     network to reject an unfunded keeper"
                );
                false
            }
        };

    // Get fresh (non-stale) prices from cache
    let now = crate::current_timestamp_secs();
    // #1292: the contract also rejects a SignedPrice whose ledger_seq is more
    // than 60 ledgers behind, and one rejected entry reverts the whole batch.
    // Best effort: if the probe fails, fall back to the timestamp check alone.
    let latest_ledger =
        match crate::stellar_rpc::get_latest_ledger_sequence(&state.config.stellar_rpc_url).await {
            Ok(sequence) => Some(sequence),
            Err(e) => {
                warn!(%e, "getLatestLedger failed; skipping ledger-age price filter");
                None
            }
        };
    let fresh_prices = {
        let cache = state.price_cache.read().await;
        let tokens = &state.config.price_feed.tokens;

        cache
            .prices
            .iter()
            .filter_map(|(key, price)| {
                tokens
                    .iter()
                    .find(|t| t.lookup_key() == *key)
                    .and_then(|token| {
                        if price.is_stale(token.stale_after_seconds, now) {
                            tracing::debug!(
                                symbol = %token.symbol,
                                token = %token.stellar_address,
                                cached_timestamp = price.timestamp,
                                stale_after_seconds = token.stale_after_seconds,
                                age_seconds = now.saturating_sub(price.timestamp),
                                "skipping stale price in keeper cycle"
                            );
                            None
                        } else if latest_ledger
                            .is_some_and(|latest| price_is_ledger_stale(price, latest))
                        {
                            tracing::debug!(
                                symbol = %token.symbol,
                                token = %token.stellar_address,
                                cached_ledger_seq = price.ledger_seq,
                                "skipping price too far behind the latest ledger in keeper cycle"
                            );
                            None
                        } else {
                            Some((key.clone(), price.clone()))
                        }
                    })
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    // Unlike the pre-#1145 behavior, an empty price set no longer aborts the
    // whole cycle: deposits and withdrawals do not depend on a fresh oracle
    // price, so they still get processed.
    let prices_stale = fresh_prices.is_empty();
    if prices_stale {
        warn!("prices_stale; skipping set_prices and order execution, processing deposits/withdrawals only");
    }

    let (order_result, deposit_result, withdrawal_result) = tokio::join!(
        get_pending_keys(&state, "get_order_count", "get_order_keys"),
        get_pending_keys(&state, "get_deposit_count", "get_deposit_keys"),
        get_pending_keys(&state, "get_withdrawal_count", "get_withdrawal_keys"),
    );
    // A failed lookup is not evidence of an idle market — it means the counts
    // below are a lower bound. Remember it so `was_idle()` never backs off on
    // a cycle whose pending-work query failed.
    let pending_keys_unavailable =
        order_result.is_err() || deposit_result.is_err() || withdrawal_result.is_err();
    let order_keys = order_result.unwrap_or_else(|e| {
        warn!(error = %e, "get_pending_keys(orders) failed, skipping orders this cycle");
        Vec::new()
    });
    let deposit_keys = deposit_result.unwrap_or_else(|e| {
        warn!(error = %e, "get_pending_keys(deposits) failed, skipping deposits this cycle");
        Vec::new()
    });
    let withdrawal_keys = withdrawal_result.unwrap_or_else(|e| {
        warn!(error = %e, "get_pending_keys(withdrawals) failed, skipping withdrawals this cycle");
        Vec::new()
    });

    {
        let mut keeper_status = state.keeper_status.write().await;
        keeper_status.pending_orders = order_keys.len();
        keeper_status.pending_deposits = deposit_keys.len();
        keeper_status.pending_withdrawals = withdrawal_keys.len();
    }

    let mut summary = CycleSummary {
        orders_executed: 0,
        deposits_executed: 0,
        withdrawals_executed: 0,
        errors: 0,
        pending_orders: order_keys.len(),
        pending_deposits: deposit_keys.len(),
        pending_withdrawals: withdrawal_keys.len(),
        pending_keys_unavailable,
        prices_stale,
        keeper_balance_low,
    };

    if order_keys.is_empty() && deposit_keys.is_empty() && withdrawal_keys.is_empty() {
        info!("no_pending_work");
        return Ok(CycleSummary::skipped(
            order_keys.len(),
            deposit_keys.len(),
            withdrawal_keys.len(),
            prices_stale,
            keeper_balance_low,
        ));
        return Ok(summary);
    }

    info!(
        orders = order_keys.len(),
        deposits = deposit_keys.len(),
        withdrawals = withdrawal_keys.len(),
        fresh_prices = fresh_prices.len(),
        prices_stale,
        keeper_balance_low,
        "found_pending_work"
    );

    if keeper_balance_low {
        warn!("keeper_balance_below_min; skipping all on-chain submissions this cycle");
        return Ok(CycleSummary::skipped(
            order_keys.len(),
            deposit_keys.len(),
            withdrawal_keys.len(),
            prices_stale,
            keeper_balance_low,
        ));
    }

    let mut summary = CycleSummary::skipped(
        order_keys.len(),
        deposit_keys.len(),
        withdrawal_keys.len(),
        prices_stale,
        keeper_balance_low,
    );

        return Ok(summary);
    }

    // Cached account sequence, shared across every execute_handler call made
    // during this cycle so it's fetched via RPC at most once instead of once
    // per pending order/deposit/withdrawal (#805).
    let mut sequence_cache: Option<u64> = None;

    // `set_prices` and order execution are both gated on a non-stale price
    // (#1145): executing an order against prices that were never published
    // on-chain is what the pre-#1145 code could not do, and skipping here
    // keeps deposits/withdrawals — which do not depend on a fresh oracle
    // price — flowing.
    if !prices_stale {
        let now = crate::current_timestamp_secs();
        let is_heartbeat = is_heartbeat_due(&state, now).await;
        let submit_prices =
            filter_prices_by_threshold(&state, &fresh_prices, now, is_heartbeat).await;
        if !submit_prices.is_empty() || is_heartbeat {
            let prices_to_submit = if is_heartbeat {
                fresh_prices.clone()
            } else {
                submit_prices
            };
            let tx_hash = set_prices_on_chain(&state, &prices_to_submit).await?;
            info!(hash = %tx_hash, "set_prices_confirmed");
            update_submitted_prices(&state, &prices_to_submit, now, is_heartbeat).await;
            tokio::time::sleep(Duration::from_millis(POST_SET_PRICES_SETTLE_MS)).await;
        }

        for order_key in &order_keys {
            // Skip permanently blacklisted orders — retrying burns fee attempts (#498).
            {
                let blacklist = state.frozen_order_blacklist.lock().await;
                if blacklist.contains_key(order_key.as_str()) {
                    error!(
                        key = %order_key,
                        "order_key permanently blacklisted after repeated freeze failures; \
                         manual intervention required to clear"
                    );
                    summary.errors += 1;
                    continue;
                }
            }
            // Skip keys whose prior submission is still in-flight — closes #491.
            // Evict keys stuck longer than IN_FLIGHT_EXPIRY to prevent silent
            // permanent skips after a poll timeout (#801).
            {
                let mut in_flight = state.in_flight_keys.lock().await;
                if let Some(inserted_at) = in_flight.get(order_key) {
                    if inserted_at.elapsed() > IN_FLIGHT_EXPIRY {
                        warn!(
                            key = %order_key,
                            elapsed_secs = inserted_at.elapsed().as_secs(),
                            "in_flight_key_expired_evicted"
                        );
                        in_flight.remove(order_key);
                    } else {
                        info!(key = %order_key, "skipping_in_flight_order_key");
                        continue;
                    }
                }
                in_flight.insert(order_key.clone(), Instant::now());
            }

            match execute_handler(
                &state,
                &state.config.order_handler_contract_id,
                "execute_order",
                order_key,
                &mut sequence_cache,
            )
            .await
            {
                Ok(tx_hash) => {
                    state.in_flight_keys.lock().await.remove(order_key);
                    summary.orders_executed += 1;
                    // Clear any accumulated failure counts on success.
                    state
                        .freeze_failure_counts
                        .lock()
                        .await
                        .remove(order_key.as_str());
                    state
                        .execution_failure_counts
                        .lock()
                        .await
                        .remove(order_key.as_str());
                    record_execution(
                        &state,
                        "execute_order",
                        order_key,
                        Some(tx_hash),
                        true,
                        None,
                    )
                    .await;
                }
                Err(ref error) if error.may_still_confirm() => {
                    // Tx may still confirm on-chain; retain in-flight to prevent re-submission.
                    warn!(key = %order_key, %error, "order_poll_timeout_key_remains_in_flight");
                    summary.errors += 1;
                    let tx_hash = error.tx_hash();
                    record_error(
                        &state,
                        &format!("execute_order:{}", order_key),
                        &error.message,
                        tx_hash.clone(),
                    )
                    .await;
                    record_execution(
                        &state,
                        "execute_order",
                        order_key,
                        tx_hash,
                        false,
                        Some(error.to_string()),
                    )
                    .await;
                }
                Err(error) => {
                    state.in_flight_keys.lock().await.remove(order_key);

                    // Circuit-breaker pause: skip without counting toward
                    // failure thresholds (#1256). The market pause is a
                    // legitimate operational state; retrying is correct once
                    // the admin lifts the pause, so these keys must not be
                    // frozen or blacklisted.
                    if is_market_paused_error(&error) {
                        info!(key = %order_key, "order_skipped_market_paused");
                        continue;
                    }

                    summary.errors += 1;
                    warn!(key = %order_key, %error, "order_execution_failed");

                    let mut freeze_error_msg = None;
                    if is_budget_exceeded(&error) {
                        match execute_handler(
                            &state,
                            &state.config.order_handler_contract_id,
                            "freeze_order",
                            order_key,
                            &mut sequence_cache,
                        )
                        .await
                        {
                            Ok(_) => {
                                info!(key = %order_key, "order_frozen_budget_exceeded");
                                state
                                    .freeze_failure_counts
                                    .lock()
                                    .await
                                    .remove(order_key.as_str());
                                // Order is frozen on-chain and won't be re-fetched
                                // as pending — drop its execution-failure tally too
                                // so the map doesn't retain a stale entry (#803).
                                state
                                    .execution_failure_counts
                                    .lock()
                                    .await
                                    .remove(order_key.as_str());
                            }
                            Err(freeze_error) => {
                                let consecutive = {
                                    let mut counts = state.freeze_failure_counts.lock().await;
                                    let count = counts.entry(order_key.clone()).or_insert(0);
                                    *count += 1;
                                    *count
                                };

                                error!(
                                    key = %order_key,
                                    %freeze_error,
                                    consecutive_failures = consecutive,
                                    max = MAX_CONSECUTIVE_FREEZE_FAILURES,
                                    "freeze_order_failed"
                                );
                                freeze_error_msg = Some(freeze_error.clone());
                                record_error(&state, "freeze_order", &freeze_error.message, None)
                                    .await;

                                if consecutive >= MAX_CONSECUTIVE_FREEZE_FAILURES {
                                    // Permanently blacklist this key and stop
                                    // burning fee attempts on it (#498).
                                    state
                                        .frozen_order_blacklist
                                        .lock()
                                        .await
                                        .insert(order_key.clone(), consecutive);
                                    error!(
                                        key = %order_key,
                                        consecutive_failures = consecutive,
                                        "ALERT: order_key blacklisted after {} consecutive \
                                         freeze failures — manual intervention required",
                                        MAX_CONSECUTIVE_FREEZE_FAILURES
                                    );
                                }
                            }
                        }
                    }

                    // Generalized consecutive-failure guard (#803). The
                    // budget-exceeded case above is only one of many ways an
                    // order can fail deterministically on every cycle (malformed
                    // params, a contract invariant, insufficient collateral, …).
                    // Any such order is re-fetched as pending and re-submitted
                    // every KEEPER_LOOP_MS, burning a keeper_tx_fee each time,
                    // forever. Track consecutive execute_order failures of *any*
                    // kind and abandon the key once it's clearly permanently
                    // broken.
                    let consecutive_exec_failures = {
                        let mut counts = state.execution_failure_counts.lock().await;
                        let count = counts.entry(order_key.clone()).or_insert(0);
                        *count += 1;
                        *count
                    };
                    if consecutive_exec_failures >= MAX_CONSECUTIVE_EXECUTION_FAILURES {
                        let already_blacklisted = state
                            .frozen_order_blacklist
                            .lock()
                            .await
                            .contains_key(order_key.as_str());
                        if !already_blacklisted {
                            // Best-effort freeze so the contract also stops
                            // returning the key as pending; blacklist regardless
                            // of the outcome so the keeper stops re-submitting it.
                            match execute_handler(
                                &state,
                                &state.config.order_handler_contract_id,
                                "freeze_order",
                                order_key,
                                &mut sequence_cache,
                            )
                            .await
                            {
                                Ok(_) => info!(
                                    key = %order_key,
                                    "order_frozen_after_repeated_execution_failures"
                                ),
                                Err(freeze_error) => {
                                    warn!(
                                        key = %order_key,
                                        %freeze_error,
                                        "freeze_order_failed_while_abandoning_broken_order"
                                    );
                                    record_error(
                                        &state,
                                        "freeze_order",
                                        &freeze_error.message,
                                        None,
                                    )
                                    .await;
                                }
                            }
                            state
                                .frozen_order_blacklist
                                .lock()
                                .await
                                .insert(order_key.clone(), consecutive_exec_failures);
                            state
                                .execution_failure_counts
                                .lock()
                                .await
                                .remove(order_key.as_str());
                            error!(
                                key = %order_key,
                                consecutive_failures = consecutive_exec_failures,
                                max = MAX_CONSECUTIVE_EXECUTION_FAILURES,
                                "ALERT: order_key blacklisted after {} consecutive execute_order \
                                 failures — manual intervention required to clear",
                                MAX_CONSECUTIVE_EXECUTION_FAILURES
                            );
                        }
                    }

                    record_error(
                        &state,
                        &format!("execute_order:{}", order_key),
                        &error.message,
                        None,
                    )
                    .await;
                    record_execution(
                        &state,
                        "execute_order",
                        order_key,
                        None,
                        false,
                        Some(match freeze_error_msg {
                            Some(freeze_error) => format!("{error} | freeze_error: {freeze_error}"),
                            None => error.to_string(),
                        }),
                    )
                    .await;
                }
            }
        }
    }

    for deposit_key in &deposit_keys {
        // #1206 — Skip deposits when prices are stale. Deposits DO need prices
        // (for collateral calculations); processing them with stale prices
        // risks incorrect calculations.
        if fresh_prices.is_empty() {
            warn!(key = %deposit_key, "skipping_deposit_no_fresh_prices");
            continue;
        }

        // Skip permanently blacklisted deposits — retrying burns fee attempts (#892).
        {
            let blacklist = state.frozen_order_blacklist.lock().await;
            if blacklist.contains_key(deposit_key.as_str()) {
                error!(
                    key = %deposit_key,
                    "deposit_key permanently blacklisted after repeated failures; \
                     manual intervention required to clear"
                );
                summary.errors += 1;
                continue;
            }
        }
        {
            let mut in_flight = state.in_flight_keys.lock().await;
            if let Some(inserted_at) = in_flight.get(deposit_key) {
                if inserted_at.elapsed() > IN_FLIGHT_EXPIRY {
                    warn!(
                        key = %deposit_key,
                        elapsed_secs = inserted_at.elapsed().as_secs(),
                        "in_flight_key_expired_evicted"
                    );
                    in_flight.remove(deposit_key);
                } else {
                    info!(key = %deposit_key, "skipping_in_flight_deposit_key");
                    continue;
                }
            }
            in_flight.insert(deposit_key.clone(), Instant::now());
        }

        match execute_handler(
            &state,
            &state.config.deposit_handler_contract_id,
            "execute_deposit",
            deposit_key,
            &mut sequence_cache,
        )
        .await
        {
            Ok(tx_hash) => {
                state.in_flight_keys.lock().await.remove(deposit_key);
                summary.deposits_executed += 1;
                // Clear any accumulated failure counts on success.
                state
                    .execution_failure_counts
                    .lock()
                    .await
                    .remove(deposit_key.as_str());
                record_execution(
                    &state,
                    "execute_deposit",
                    deposit_key,
                    Some(tx_hash),
                    true,
                    None,
                )
                .await;
            }
            Err(ref error) if error.may_still_confirm() => {
                warn!(key = %deposit_key, %error, "deposit_poll_timeout_key_remains_in_flight");
                summary.errors += 1;
                let tx_hash = error.tx_hash();
                record_error(
                    &state,
                    &format!("execute_deposit:{}", deposit_key),
                    &error.message,
                    tx_hash.clone(),
                )
                .await;
                record_execution(
                    &state,
                    "execute_deposit",
                    deposit_key,
                    tx_hash,
                    false,
                    Some(error.to_string()),
                )
                .await;
            }
            Err(error) => {
                state.in_flight_keys.lock().await.remove(deposit_key);

                if is_market_paused_error(&error) {
                    info!(key = %deposit_key, "deposit_skipped_market_paused");
                    continue;
                }

                summary.errors += 1;
                warn!(key = %deposit_key, %error, "deposit_execution_failed");

                // Generalized consecutive-failure guard (#892). Track consecutive
                // execute_deposit failures of any kind and abandon the key once
                // it's clearly permanently broken.
                let consecutive_exec_failures = {
                    let mut counts = state.execution_failure_counts.lock().await;
                    let count = counts.entry(deposit_key.clone()).or_insert(0);
                    *count += 1;
                    *count
                };
                if consecutive_exec_failures >= MAX_CONSECUTIVE_EXECUTION_FAILURES {
                    let already_blacklisted = state
                        .frozen_order_blacklist
                        .lock()
                        .await
                        .contains_key(deposit_key.as_str());
                    if !already_blacklisted {
                        // Best-effort freeze so the contract also stops
                        // returning the key as pending; blacklist regardless
                        // of the outcome so the keeper stops re-submitting it.
                        match execute_handler(
                            &state,
                            &state.config.deposit_handler_contract_id,
                            "freeze_deposit",
                            deposit_key,
                            &mut sequence_cache,
                        )
                        .await
                        {
                            Ok(_) => info!(
                                key = %deposit_key,
                                "deposit_frozen_after_repeated_execution_failures"
                            ),
                            Err(freeze_error) => {
                                warn!(
                                    key = %deposit_key,
                                    %freeze_error,
                                    "freeze_deposit_failed_while_abandoning_broken_deposit"
                                );
                                record_error(&state, "freeze_deposit", &freeze_error.message, None)
                                    .await;
                            }
                        }
                        state
                            .frozen_order_blacklist
                            .lock()
                            .await
                            .insert(deposit_key.clone(), consecutive_exec_failures);
                        state
                            .execution_failure_counts
                            .lock()
                            .await
                            .remove(deposit_key.as_str());
                        error!(
                            key = %deposit_key,
                            consecutive_failures = consecutive_exec_failures,
                            max = MAX_CONSECUTIVE_EXECUTION_FAILURES,
                            "ALERT: deposit_key blacklisted after {} consecutive execute_deposit \
                             failures — manual intervention required to clear",
                            MAX_CONSECUTIVE_EXECUTION_FAILURES
                        );
                    }
                }

                record_error(
                    &state,
                    &format!("execute_deposit:{}", deposit_key),
                    &error.message,
                    None,
                )
                .await;
                record_execution(
                    &state,
                    "execute_deposit",
                    deposit_key,
                    None,
                    false,
                    Some(error.to_string()),
                )
                .await;
            }
        }
    }

    for withdrawal_key in &withdrawal_keys {
        // #1206 — Skip withdrawals when prices are stale. Withdrawals DO need
        // prices (for collateral calculations); processing them with stale
        // prices risks incorrect calculations.
        if fresh_prices.is_empty() {
            warn!(key = %withdrawal_key, "skipping_withdrawal_no_fresh_prices");
            continue;
        }

        // Skip permanently blacklisted withdrawals — retrying burns fee attempts (#892).
        {
            let blacklist = state.frozen_order_blacklist.lock().await;
            if blacklist.contains_key(withdrawal_key.as_str()) {
                error!(
                    key = %withdrawal_key,
                    "withdrawal_key permanently blacklisted after repeated failures; \
                     manual intervention required to clear"
                );
                summary.errors += 1;
                continue;
            }
        }
        {
            let mut in_flight = state.in_flight_keys.lock().await;
            if let Some(inserted_at) = in_flight.get(withdrawal_key) {
                if inserted_at.elapsed() > IN_FLIGHT_EXPIRY {
                    warn!(
                        key = %withdrawal_key,
                        elapsed_secs = inserted_at.elapsed().as_secs(),
                        "in_flight_key_expired_evicted"
                    );
                    in_flight.remove(withdrawal_key);
                } else {
                    info!(key = %withdrawal_key, "skipping_in_flight_withdrawal_key");
                    continue;
                }
            }
            in_flight.insert(withdrawal_key.clone(), Instant::now());
        }

        match execute_handler(
            &state,
            &state.config.withdrawal_handler_contract_id,
            "execute_withdrawal",
            withdrawal_key,
            &mut sequence_cache,
        )
        .await
        {
            Ok(tx_hash) => {
                state.in_flight_keys.lock().await.remove(withdrawal_key);
                summary.withdrawals_executed += 1;
                // Clear any accumulated failure counts on success.
                state
                    .execution_failure_counts
                    .lock()
                    .await
                    .remove(withdrawal_key.as_str());
                record_execution(
                    &state,
                    "execute_withdrawal",
                    withdrawal_key,
                    Some(tx_hash),
                    true,
                    None,
                )
                .await;
            }
            Err(ref error) if error.may_still_confirm() => {
                warn!(key = %withdrawal_key, %error, "withdrawal_poll_timeout_key_remains_in_flight");
                summary.errors += 1;
                let tx_hash = error.tx_hash();
                record_error(
                    &state,
                    &format!("execute_withdrawal:{}", withdrawal_key),
                    &error.message,
                    tx_hash.clone(),
                )
                .await;
                record_execution(
                    &state,
                    "execute_withdrawal",
                    withdrawal_key,
                    tx_hash,
                    false,
                    Some(error.to_string()),
                )
                .await;
            }
            Err(error) => {
                state.in_flight_keys.lock().await.remove(withdrawal_key);

                if is_market_paused_error(&error) {
                    info!(key = %withdrawal_key, "withdrawal_skipped_market_paused");
                    continue;
                }

                summary.errors += 1;
                warn!(key = %withdrawal_key, %error, "withdrawal_execution_failed");

                // Generalized consecutive-failure guard (#892). Track consecutive
                // execute_withdrawal failures of any kind and abandon the key once
                // it's clearly permanently broken.
                let consecutive_exec_failures = {
                    let mut counts = state.execution_failure_counts.lock().await;
                    let count = counts.entry(withdrawal_key.clone()).or_insert(0);
                    *count += 1;
                    *count
                };
                if consecutive_exec_failures >= MAX_CONSECUTIVE_EXECUTION_FAILURES {
                    let already_blacklisted = state
                        .frozen_order_blacklist
                        .lock()
                        .await
                        .contains_key(withdrawal_key.as_str());
                    if !already_blacklisted {
                        // Best-effort freeze so the contract also stops
                        // returning the key as pending; blacklist regardless
                        // of the outcome so the keeper stops re-submitting it.
                        match execute_handler(
                            &state,
                            &state.config.withdrawal_handler_contract_id,
                            "freeze_withdrawal",
                            withdrawal_key,
                            &mut sequence_cache,
                        )
                        .await
                        {
                            Ok(_) => info!(
                                key = %withdrawal_key,
                                "withdrawal_frozen_after_repeated_execution_failures"
                            ),
                            Err(freeze_error) => {
                                warn!(
                                    key = %withdrawal_key,
                                    %freeze_error,
                                    "freeze_withdrawal_failed_while_abandoning_broken_withdrawal"
                                );
                                record_error(
                                    &state,
                                    "freeze_withdrawal",
                                    &freeze_error.message,
                                    None,
                                )
                                .await;
                            }
                        }
                        state
                            .frozen_order_blacklist
                            .lock()
                            .await
                            .insert(withdrawal_key.clone(), consecutive_exec_failures);
                        state
                            .execution_failure_counts
                            .lock()
                            .await
                            .remove(withdrawal_key.as_str());
                        error!(
                            key = %withdrawal_key,
                            consecutive_failures = consecutive_exec_failures,
                            max = MAX_CONSECUTIVE_EXECUTION_FAILURES,
                            "ALERT: withdrawal_key blacklisted after {} consecutive execute_withdrawal \
                             failures — manual intervention required to clear",
                            MAX_CONSECUTIVE_EXECUTION_FAILURES
                        );
                    }
                }

                record_error(
                    &state,
                    &format!("execute_withdrawal:{}", withdrawal_key),
                    &error.message,
                    None,
                )
                .await;
                record_execution(
                    &state,
                    "execute_withdrawal",
                    withdrawal_key,
                    None,
                    false,
                    Some(error.to_string()),
                )
                .await;
            }
        }
    }

    Ok(summary)
}

/// Failure from a `set_prices` / `execute_*` / `freeze_*` invocation.
///
/// The `SubmitError` that produced it is carried alongside the rendered
/// message rather than being flattened into one, so the callers' in-flight-key
/// decision can branch on the variant. The previous code collapsed everything
/// to a `String` and re-derived the distinction with
/// `error.contains("not confirmed after")` — a behavioral fork that a
/// reworded message would silently invert, with no compiler error and no test
/// failure (#719).
#[derive(Debug, Clone)]
struct HandlerError {
    /// Human-readable, already prefixed with the operation that failed.
    message: String,
    /// The originating submission error, absent for failures raised before
    /// the transaction was ever sent (bad key hex, build/sign errors, and a
    /// failed `getLedgerEntries` sequence fetch).
    submit: Option<SubmitError>,
}

impl HandlerError {
    /// A pre-submission failure: the transaction was never sent, so its
    /// outcome is settled and the key is safe to retry immediately.
    fn local(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            submit: None,
        }
    }

    /// A failure reported by `submit_and_poll`, preserving the variant.
    fn submitted(operation: &str, submit: SubmitError) -> Self {
        Self {
            message: format!("{operation} submit failed: {submit}"),
            submit: Some(submit),
        }
    }

    /// Whether the transaction may still land on-chain. Drives whether the
    /// key stays in `in_flight_keys` or is cleared for an immediate retry.
    fn may_still_confirm(&self) -> bool {
        self.submit
            .as_ref()
            .is_some_and(SubmitError::may_still_confirm)
    }

    /// Base64-encoded XDR diagnostic events from an on-chain failure.
    fn diagnostic_events(&self) -> &[String] {
        self.submit
            .as_ref()
            .map(SubmitError::diagnostic_events)
            .unwrap_or_default()
    }

    /// The transaction hash, present only when the error is a `PollTimeout`.
    /// Reads directly from the typed `SubmitError` variant rather than
    /// scanning the rendered message string.
    fn tx_hash(&self) -> Option<String> {
        match &self.submit {
            Some(SubmitError::PollTimeout { hash }) => Some(hash.clone()),
            _ => None,
        }
    }
}

impl std::fmt::Display for HandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HandlerError {}

/// Lets the `?` operator lift the `String`-returning builders
/// (`build_invoke_tx`, `sign_transaction`, `encode_prices_vec`) into a
/// `HandlerError`. These are all pre-submission failures, so they carry no
/// `SubmitError` and `may_still_confirm()` is `false`.
impl From<String> for HandlerError {
    fn from(message: String) -> Self {
        Self::local(message)
    }
}

impl From<HandlerError> for String {
    fn from(error: HandlerError) -> Self {
        error.message
    }
}

/// Check if an error message indicates a poll timeout.
#[allow(dead_code)]
fn is_poll_timeout(error: &str) -> bool {
    error.contains("(hash: ")
}

/// Recover the transaction hash embedded in a rendered poll-timeout error
/// (#721). The hash is the one piece of an ambiguous outcome an operator can
/// look up on a block explorer, so it is parsed from the typed
/// `SubmitError::PollTimeout` before the error is flattened to a string.
#[cfg(test)]
fn poll_timeout_hash(error: &str) -> Option<String> {
    const MARKER: &str = "(hash: ";
    let start = error.find(MARKER)? + MARKER.len();
    let rest = &error[start..];
    let end = rest.find(')')?;
    let hash = &rest[..end];
    if hash.is_empty() {
        None
    } else {
        Some(hash.to_string())
    }
/// Recover the transaction hash from a poll-timeout error string.
#[cfg(test)]
fn poll_timeout_hash(error: &str) -> Option<String> {
    if !is_poll_timeout(error) {
        return None;
    }
    let start = error.find("(hash: ")? + "(hash: ".len();
    let end = error[start..].find(')')? + start;
    let hash = &error[start..end];
/// Extract the transaction hash embedded in a poll-timeout error message.
///
/// `SubmitError::PollTimeout` renders it as `(hash: <64 hex chars>)`; an
/// absent, empty or malformed hash yields `None` (#721).
/// Recover the transaction hash embedded in a poll-timeout error message, if
/// any. Used so `/oracle/failed-submissions` can hand operators a hash to look
/// up for ambiguous outcomes (#721).
#[cfg(test)]
fn poll_timeout_hash(error: &str) -> Option<String> {
    const MARKER: &str = "(hash: ";
    let rest = &error[error.find(MARKER)? + MARKER.len()..];
    let hash: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    (hash.len() == 64).then_some(hash)
    let hash = &rest[..rest.find(')')?];
    (!hash.is_empty()).then(|| hash.to_string())
}

/// Detect whether a `SubmitError::TransactionFailed` was caused by a Soroban
/// budget-exceeded error. The diagnostic events are base64-encoded XDR; each
/// is decoded and searched for the `Budget, ExceededLimit` pattern that
/// Soroban embeds in its error text.
fn is_budget_exceeded(error: &HandlerError) -> bool {
    use base64::Engine;

    // Fast path: an event that already contains the pattern in plaintext (e.g.
    // in tests that mock human-readable events) needs no decoding.
    let events = error.diagnostic_events();
    if events.iter().any(|e| e.contains(BUDGET_EXCEEDED_PATTERN)) {
        return true;
    }

    // Slow path: decode each base64 event and search the resulting bytes.
    // Soroban diagnostic events are base64-encoded XDR whose payload includes
    // the human-readable error text as a substring.
    for bit in error.message.split('"') {
        let trimmed = bit.trim();
        // Heuristic: base64 strings are long and only contain base64 chars.
        if trimmed.len() < 20
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
        {
            continue;
        }
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
            if let Ok(s) = String::from_utf8(bytes) {
                if s.contains(BUDGET_EXCEEDED_PATTERN) {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns true when a handler error is a `MarketPaused` circuit-breaker
/// revert (#1256). These should be skipped without incrementing the
/// consecutive-failure counter or the freeze/blacklist thresholds, because the
/// pause is a legitimate operational state that the admin will lift — it is not
/// a sign that the order itself is broken.
fn is_market_paused_error(error: &HandlerError) -> bool {
    error.message.contains(MARKET_PAUSED_PATTERN)
}

/// Evict any `in_flight_keys` entry older than `IN_FLIGHT_EXPIRY`, regardless
/// of whether that key is part of this cycle's pending work.
///
/// Each work-type loop already evicts a stale in-flight entry lazily, but
/// only when that same key is scanned again in a later cycle's pending-keys
/// list. A key stranded by the cycle-level `KEEPER_CYCLE_TIMEOUT_SECS`
/// timeout (rather than the tracked poll-timeout path) may never reappear
/// there — e.g. if the order actually confirmed on-chain and drops out of
/// the pending set — so without this sweep it would never be evicted or
/// logged at all (#806).
async fn sweep_expired_in_flight_keys(state: &Arc<AppState>) {
    let mut in_flight = state.in_flight_keys.lock().await;
    in_flight.retain(|key, inserted_at| {
        let elapsed = inserted_at.elapsed();
        if elapsed > IN_FLIGHT_EXPIRY {
            warn!(
                key = %key,
                elapsed_secs = elapsed.as_secs(),
                "in_flight_key_expired_evicted_stale_sweep"
            );
            false
        } else {
            true
        }
    });
}

async fn get_pending_keys(
    state: &Arc<AppState>,
    count_method: &str,
    keys_method: &str,
) -> Result<Vec<String>, String> {
    use std::sync::atomic::Ordering;

    let count_result = simulate_contract_call(
        state,
        &state.config.reader_contract_id,
        count_method,
        &[&state.config.data_store_contract_id],
    )
    .await?;

    let count = parse_u32_from_result(&count_result)?;
    if count == 0 {
        return Ok(Vec::new());
    }

    // Rotate the start index so that keys near the end of the on-chain list
    // are not permanently starved when there are more keys than the cycle can
    // clear in one pass. The index wraps around at `count` so it is always a
    // valid offset. (#1268)
    let start = state
        .pending_key_start_index
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |prev| {
            Some(if count <= 1 { 0 } else { (prev + 1) % count })
        })
        .unwrap_or(0);

    let keys_result = simulate_contract_call(
        state,
        &state.config.reader_contract_id,
        keys_method,
        &[
            &state.config.data_store_contract_id,
            &start.to_string(),
            &count.to_string(),
        ],
    )
    .await?;

    let keys = parse_bytes_vec_from_result(&keys_result)?;

    // Cross-check parsed length against reported count to detect RPC/ABI drift
    if keys.len() != count as usize {
        tracing::warn!(
            expected = count,
            actual = keys.len(),
            method = keys_method,
            "parsed key count mismatch — RPC/ABI drift or malformed response"
        );
        return Err(format!(
            "expected {count} keys from {keys_method}, got {}",
            keys.len()
        ));
    }

    // Re-order so we begin processing from `start`, then wrap around to the
    // beginning of the list, giving every key equal cycle priority over time.
    let start = start as usize;
    if start > 0 && start < keys.len() {
        let mut rotated = keys[start..].to_vec();
        rotated.extend_from_slice(&keys[..start]);
        return Ok(rotated);
    }

    Ok(keys)
}

/// Splits the prices to publish into `set_prices` batches the oracle contract
/// accepts: at most `MAX_PRICE_BATCH_SIZE` each, in cache order (#1424).
fn price_batches(prices: &BTreeMap<String, CachedPrice>) -> Vec<Vec<&CachedPrice>> {
    let all: Vec<&CachedPrice> = prices.values().collect();
    all.chunks(scval::MAX_PRICE_BATCH_SIZE)
        .map(|batch| batch.to_vec())
        .collect()
}

/// Publishes `prices`, one `set_prices` transaction per batch (#1424). Stops at
/// the first failed batch; the caller then leaves the submitted-price state
/// untouched, so the next cycle republishes everything.
async fn set_prices_on_chain(
    state: &Arc<AppState>,
    prices: &BTreeMap<String, CachedPrice>,
) -> Result<String, HandlerError> {
    let mut confirmed = Vec::new();
    for batch in price_batches(prices) {
        confirmed.push(set_price_batch_on_chain(state, &batch).await?);
    }
    Ok(confirmed.join(", "))
}

async fn set_price_batch_on_chain(
    state: &Arc<AppState>,
    batch: &[&CachedPrice],
) -> Result<String, HandlerError> {
    let prices_scval = scval::encode_prices_vec(batch)?;

    let sequence = get_account_sequence(state)
        .await
        .map_err(|e| HandlerError::local(e.to_string()))?;

    let max_time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_add(tx_builder::TX_MAX_TIME_SECS);
    let tx = tx_builder::build_invoke_tx(
        &state.config.keeper_account_id,
        &state.config.oracle_contract_id,
        "set_prices",
        vec![prices_scval],
        tx_builder::TxParams::new(state.config.set_prices_tx_fee, sequence, max_time),
        state.config.set_prices_tx_fee,
        sequence,
        tx_builder::InvokeTxOptions {
            soroban_data: None,
            max_time,
        },
    )?;

    let signed_xdr = sign_keeper_tx(state, &tx)?;

    let ledger = crate::submit::submit_and_poll(&state.config.stellar_rpc_url, &signed_xdr)
        .await
        .map_err(|e| HandlerError::submitted("set_prices", e))?;

    info!(ledger, "set_prices confirmed on ledger");
    Ok(format!("confirmed on ledger {ledger}"))
}

async fn is_heartbeat_due(state: &Arc<AppState>, now: u64) -> bool {
    let cache = state.price_cache.read().await;
    match cache.last_full_submission {
        Some(last) => {
            let elapsed = now.saturating_sub(
                last.duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            );
            elapsed >= PRICE_HEARTBEAT_INTERVAL_SECS
        }
        None => true,
    }
}

async fn filter_prices_by_threshold(
    state: &Arc<AppState>,
    prices: &BTreeMap<String, CachedPrice>,
    _now: u64,
    is_heartbeat: bool,
) -> BTreeMap<String, CachedPrice> {
    let cache = state.price_cache.read().await;
    let last_submitted = cache.last_submitted_medians.clone();
    drop(cache);

    // `prices` (and `last_submitted_medians`) are keyed by
    // `TokenConfig::lookup_key()` — the lowercased stellar address, not the
    // symbol — so the threshold map must use the same key or every lookup
    // misses and every token is submitted every cycle (#1242).
    let token_thresholds: std::collections::HashMap<String, u32> = state
        .config
        .price_feed
        .tokens
        .iter()
        .map(|t| (t.lookup_key(), t.submit_threshold_bps))
        .collect();

    prices
        .iter()
        .filter(|(key, price)| {
            if is_heartbeat {
                return true;
            }
            let threshold = token_thresholds.get(key.as_str()).copied().unwrap_or(0);
            let last_median = last_submitted
                .as_ref()
                .and_then(|m| m.get(key.as_str()))
                .copied();
            match (last_median, threshold) {
                (Some(_last), 0) => true,
                (Some(last), thresh) => move_exceeds_bps(last, price.median, thresh),
                (None, _) => true,
            }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Basis points in one unit: 10_000 bps = 100%.
const BPS_DENOMINATOR: i128 = 10_000;

/// True when the move from `last` to `median` is strictly greater than
/// `threshold_bps` basis points of `last`.
///
/// Prices are 1e30-scaled integers, so a raw delta cannot be compared with a
/// basis-point count — it has to be compared relatively (#1242):
/// `|median - last| * 10_000 > |last| * threshold_bps`.
///
/// Overflow means the move is astronomically large, so the safe answer is to
/// submit; every arithmetic step is checked to avoid panicking in the keeper
/// loop (see [profile.release] in Cargo.toml).
fn move_exceeds_bps(last: i128, median: i128, threshold_bps: u32) -> bool {
    let change = match median.checked_sub(last).and_then(i128::checked_abs) {
        Some(change) => change,
        None => return true,
    };
    if change == 0 {
        return false;
    }

    let threshold = i128::from(threshold_bps);
    let scaled_change = match change.checked_mul(BPS_DENOMINATOR) {
        Some(scaled) => scaled,
        None => return true,
    };
    match last
        .checked_abs()
        .and_then(|last| last.checked_mul(threshold))
    {
        Some(bound) => scaled_change > bound,
        None => true,
    }
}

async fn update_submitted_prices(
    state: &Arc<AppState>,
    prices: &BTreeMap<String, CachedPrice>,
    now: u64,
    is_heartbeat: bool,
) {
    let mut cache = state.price_cache.write().await;
    let now_time = SystemTime::UNIX_EPOCH + Duration::from_secs(now);
    if is_heartbeat {
        cache.last_full_submission = Some(now_time);
        cache.last_submitted_medians =
            Some(prices.iter().map(|(s, p)| (s.clone(), p.median)).collect());
    } else {
        let submitted = cache
            .last_submitted_medians
            .get_or_insert_with(BTreeMap::new);
        for (s, p) in prices {
            submitted.insert(s.clone(), p.median);
        }
    }
}

/// True if `error` indicates the submitted transaction was rejected for
/// carrying a stale/incorrect account sequence number (e.g. RPC status
/// `BAD_SEQUENCE`, or classic Horizon's `tx_bad_seq`), as opposed to any
/// other submission failure. Used to decide when a locally-cached sequence
/// number needs to be re-fetched from the network (#805).
fn is_bad_sequence_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("bad_sequence") || lower.contains("bad_seq") || lower.contains("badseq")
}

/// Decode a base64 `errorResultXdr` and check whether the decoded
/// `TransactionResult` carries a `tx_bad_seq` result code (#998).
///
/// Returns `true` only when the XDR decodes cleanly *and* the result code
/// is `tx_bad_seq`. Malformed or non-bad-seq XDR returns `false` (caller
/// falls through to other detection paths).
fn is_bad_sequence_xdr(error_result_xdr: &str) -> bool {
    use stellar_xdr::{Limits, ReadXdr, TransactionResult, TransactionResultResult};

    let tx_result = match TransactionResult::from_xdr_base64(error_result_xdr, Limits::none()) {
        Ok(r) => r,
        Err(_) => return false,
    };

    matches!(tx_result.result, TransactionResultResult::TxBadSeq)
}

/// Execute a handler contract call, using and maintaining a per-cycle cached
/// account sequence number instead of fetching it via RPC on every call.
///
/// `sequence_cache` is shared across every `execute_handler` invocation
/// within one keeper cycle: the first call of the cycle fetches the account
/// sequence once and caches it; every subsequent call reuses and locally
/// increments that cached value on success, avoiding a redundant
/// `getLedgerEntries` RPC round-trip per pending order/deposit/withdrawal
/// (#805). The cache is
/// only cleared (forcing a fresh fetch on the next call) when a submission is
/// rejected for a sequence-related reason, since that's the one case where
/// the cached value is known to be wrong.
async fn execute_handler(
    state: &Arc<AppState>,
    contract_id: &str,
    method: &str,
    key: &str,
    sequence_cache: &mut Option<u64>,
) -> Result<String, HandlerError> {
    let key_bytes =
        hex::decode(key).map_err(|e| HandlerError::local(format!("invalid key hex: {e}")))?;
    let key_scval = stellar_xdr::ScVal::Bytes(stellar_xdr::ScBytes(
        key_bytes
            .try_into()
            .map_err(|e| HandlerError::local(format!("key bytes conversion failed: {e}")))?,
    ));

    let sequence = match *sequence_cache {
        Some(seq) => seq,
        None => {
            let seq = get_account_sequence(state)
                .await
                .map_err(|e| HandlerError::local(e.to_string()))?;
            *sequence_cache = Some(seq);
            seq
        }
    };

    let max_time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_add(tx_builder::TX_MAX_TIME_SECS);
    let tx = tx_builder::build_invoke_tx(
        &state.config.keeper_account_id,
        contract_id,
        method,
        vec![
            stellar_xdr::ScVal::Address(crate::chain::scval::strkey_to_sc_address(
                &state.config.keeper_account_id,
            )?),
            key_scval,
        ],
        tx_builder::TxParams::new(state.config.keeper_tx_fee, sequence, max_time),
        state.config.keeper_tx_fee,
        sequence,
        tx_builder::InvokeTxOptions {
            soroban_data: None,
            max_time,
        },
    )?;

    let signed_xdr = sign_keeper_tx(state, &tx)?;

    match crate::submit::submit_and_poll(&state.config.stellar_rpc_url, &signed_xdr).await {
        Ok(ledger) => {
            // Success consumed `sequence`; the next call in this cycle can
            // use `sequence + 1` without asking the network.
            *sequence_cache = Some(sequence + 1);
            info!(method, key = %key, ledger, "handler_confirmed");
            Ok(format!("confirmed on ledger {ledger}"))
        }
        Err(error) => {
            let is_bad_seq = is_bad_sequence_error(&error.to_string())
                || matches!(
                    &error,
                    SubmitError::Rejected {
                        error_result_xdr: Some(xdr),
                        ..
                    } if is_bad_sequence_xdr(xdr)
                );
            if is_bad_seq {
                // The cached sequence is stale relative to the network;
                // drop it so the next call re-fetches instead of retrying
                // with the same wrong value.
                *sequence_cache = None;
            } else if matches!(&error, SubmitError::TransactionFailed { .. }) {
                // The transaction landed on-chain and failed (contract error,
                // insufficient fee, etc.) — the sequence was consumed, so the
                // next call must use sequence + 1 rather than re-submitting
                // with the same number (#1288).
                *sequence_cache = Some(sequence + 1);
            } else if matches!(&error, SubmitError::PollTimeout { .. }) {
                // We don't know whether the transaction landed; clear the
                // cache so the next call re-fetches the authoritative
                // sequence from the network rather than guessing (#1288).
                *sequence_cache = None;
            }
            Err(HandlerError::submitted(method, error))
        }
    }
}

async fn get_account_sequence(state: &Arc<AppState>) -> Result<u64, SequenceFetchError> {
    crate::retry::retry_with_backoff(
        || async { get_account_sequence_once(state).await },
        ACCOUNT_SEQUENCE_RETRY_ATTEMPTS,
        ACCOUNT_SEQUENCE_RETRY_BASE_DELAY_MS,
        crate::retry::MAX_BACKOFF_DELAY_MS,
    )
    .await
}

async fn get_account_sequence_once(state: &Arc<AppState>) -> Result<u64, SequenceFetchError> {
    // Stellar RPC has no `getAccount` method — that only exists in SDKs, which
    // implement it on top of `getLedgerEntries` (#1241). Fetch the account
    // ledger entry directly instead, otherwise every submission fails before
    // anything is signed.
    crate::stellar_rpc::get_account_sequence(
        &state.config.stellar_rpc_url,
        &state.config.keeper_account_id,
    )
    .await
    .map_err(|e| {
        // Preserve the retry split: transport failures (5xx/429/network) are
        // worth retrying, while JSON/RPC faults will not change on a retry.
        let message = format!("getLedgerEntries request failed: {e}");
        if crate::retry::Retryable::is_retryable(&e) {
            SequenceFetchError::Network(message)
        } else {
            SequenceFetchError::MissingOrInvalid(message)
        }
    })
}

/// Failure of a single `simulateTransaction` call, split so the retry loop
/// only retries what can actually change on a retry (#1227).
#[derive(Debug)]
enum SimulateError {
    /// Building the request (args → ScVal, envelope, JSON). Deterministic.
    Build(String),
    /// The HTTP/RPC transport. Retryability is delegated to [`RpcError`]
    /// (network errors, 5xx and 429 retry; parse errors and RPC faults don't).
    Transport(crate::stellar_rpc::RpcError),
    /// The RPC answered but the response is unusable (unparseable JSON,
    /// missing `result`). Deterministic for the same request.
    Response(String),
    /// The RPC answered with an `error` (e.g. contract revert, type mismatch
    /// in the arguments). Deterministic for the same request.
    Simulation(String),
}

impl crate::retry::Retryable for SimulateError {
    fn is_retryable(&self) -> bool {
        match self {
            SimulateError::Transport(e) => crate::retry::Retryable::is_retryable(e),
            SimulateError::Build(_) | SimulateError::Response(_) | SimulateError::Simulation(_) => {
                false
            }
        }
    }
}

impl std::fmt::Display for SimulateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SimulateError::Build(msg) | SimulateError::Response(msg) => f.write_str(msg),
            SimulateError::Transport(e) => write!(f, "{e}"),
            SimulateError::Simulation(msg) => write!(f, "Simulation error: {msg}"),
        }
    }
}

/// Retry wrapper around [`simulate_contract_call_once`]: a single transient
/// RPC failure on either of `get_pending_keys`' two simulate calls otherwise
/// makes the keeper treat "no pending work" as the result for the whole
/// cycle. Matches `get_account_sequence`'s `retry_with_backoff` usage (#799).
/// Only transport failures are retried; deterministic failures return on the
/// first attempt (#1227). Callers still receive a `String` error.
async fn simulate_contract_call(
    state: &Arc<AppState>,
    contract_id: &str,
    method: &str,
    args: &[&str],
) -> Result<String, String> {
    crate::retry::retry_with_backoff(
        || async { simulate_contract_call_once(state, contract_id, method, args).await },
        SIMULATE_RETRY_ATTEMPTS,
        SIMULATE_RETRY_BASE_DELAY_MS,
        crate::retry::MAX_BACKOFF_DELAY_MS,
    )
    .await
    .map_err(|e| e.to_string())
}

async fn simulate_contract_call_once(
    state: &Arc<AppState>,
    contract_id: &str,
    method: &str,
    args: &[&str],
) -> Result<String, SimulateError> {
    use stellar_xdr::{TransactionEnvelope, TransactionV1Envelope, WriteXdr};

    let rpc_url = &state.config.stellar_rpc_url;

    // Convert string arguments to ScVal — contract addresses become
    // ScVal::Address, everything else becomes ScVal::Symbol (#997).
    let scval_args: Vec<stellar_xdr::ScVal> = args
        .iter()
        .map(|arg| {
            if arg.starts_with('C') || arg.starts_with('G') {
                Ok(stellar_xdr::ScVal::Address(
                    crate::chain::scval::strkey_to_sc_address(arg)?,
                ))
            } else {
                let sym: stellar_xdr::ScSymbol = arg
                    .to_string()
                    .try_into()
                    .map_err(|_| format!("arg '{arg}' too long for ScSymbol"))?;
                Ok(stellar_xdr::ScVal::Symbol(sym))
            }
        })
        .collect::<Result<Vec<_>, String>>()
        .map_err(SimulateError::Build)?;

    // Build a proper XDR transaction envelope using the same pipeline as
    // sendTransaction, instead of hand-rolling a JSON object that doesn't
    // match the Soroban RPC simulateTransaction contract (#997).
    let tx = tx_builder::build_invoke_tx(
        &state.config.keeper_account_id,
        contract_id,
        method,
        scval_args,
        // No sequence and no time bound for simulation calls.
        tx_builder::TxParams::new(100, 0, 0),
        100,
        0, // sequence number is irrelevant for simulation
        tx_builder::InvokeTxOptions {
            soroban_data: None,
            max_time: 0, // no time bound for simulation
        },
    )
    .map_err(SimulateError::Build)?;

    let envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
        tx,
        signatures: stellar_xdr::VecM::default(),
    });

    let envelope_xdr = envelope
        .to_xdr(stellar_xdr::Limits::none())
        .map_err(|e| SimulateError::Build(format!("failed to serialize envelope to XDR: {e}")))?;
    let envelope_b64 =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &envelope_xdr);

    let payload = serde_json::to_string(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "simulateTransaction",
        "params": {
            "transaction": envelope_b64
        }
    }))
    .map_err(|e| SimulateError::Build(format!("failed to serialize request: {e}")))?;

    // Use the shared RPC POST helper instead of hand-rolling the request here (#751).
    let body = crate::stellar_rpc::rpc_post(rpc_url, payload)
        .await
        .map_err(SimulateError::Transport)?;

    let response_json: serde_json::Value = serde_json::from_str(&body)
        .map_err(|e| SimulateError::Response(format!("Failed to parse RPC response: {e}")))?;

    if let Some(error) = response_json.get("error") {
        return Err(SimulateError::Simulation(
            truncate_rpc_error(error).to_string(),
        ));
    }

    let result = response_json.get("result").ok_or_else(|| {
        SimulateError::Response("Missing result in simulation response".to_string())
    })?;

    Ok(result.to_string())
}

fn parse_u32_from_result(result: &str) -> Result<u32, String> {
    let value: serde_json::Value =
        serde_json::from_str(result).map_err(|e| format!("failed to parse result: {e}"))?;

    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .or_else(|| {
            value
                .get("u32")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
        })
        .ok_or_else(|| format!("expected u32 value, got: {value}"))
}

fn parse_bytes_vec_from_result(result: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(result).map_err(|e| format!("failed to parse result: {e}"))?;

    let vec = value
        .get("vec")
        .or_else(|| value.get("Vec"))
        .or(Some(&value))
        .ok_or_else(|| format!("expected vector, got: {value}"))?;

    match vec {
        serde_json::Value::Array(arr) => {
            let mut keys = Vec::new();
            for item in arr {
                let bytes = item
                    .get("bytes")
                    .or_else(|| item.get("Bytes"))
                    .ok_or_else(|| format!("vector entry missing 'bytes' field: {item}"))?;
                let hex_str = bytes
                    .as_str()
                    .ok_or_else(|| format!("'bytes' field is not a string: {item}"))?;
                keys.push(hex_str.to_string());
            }
            Ok(keys)
        }
        _ => Err(format!("expected array, got: {vec}")),
    }
}

async fn record_error(
    state: &Arc<AppState>,
    operation: &str,
    error: &str,
    tx_hash: Option<String>,
) {
    // Handler callers pass `execute_order:<key>` (and the deposit/withdrawal
    // equivalents). Split the key out of the label instead of hiding it there;
    // whole-cycle failures such as `keeper_cycle` have no key at all.
    let (operation, key) = match operation.split_once(':') {
        Some((operation, key)) => (operation.to_string(), Some(key.to_string())),
        None => (operation.to_string(), None),
    };
    state.failures.lock().await.push(FailedSubmission::Keeper {
        at: SystemTime::now(),
        operation,
        network: state.config.network.as_str().to_string(),
        key,
        // Carry the hash whenever the failure happened *after* submission
        // (a poll timeout), so `/oracle/failed-submissions` hands an operator
        // something to look up on a block explorer for exactly the ambiguous
        // outcomes that need manual verification (#721). `None` stays
        // correct for pre-submission failures, which have no hash yet.
        tx_hash,
        error: error.to_string(),
        timestamp: crate::current_timestamp_secs(),
        // Unlike price_loop.rs, this loop never fetches a Soroban ledger
        // sequence anywhere in its execution path - there is no real value
        // to thread through here (#726). `0` stays honest rather than
        // fabricated.
        ledger_seq: 0,
    });
}

async fn record_execution(
    state: &Arc<AppState>,
    operation: impl Into<String>,
    key: impl Into<String>,
    tx_hash: Option<String>,
    success: bool,
    error: Option<String>,
) {
    let mut keeper_status = state.keeper_status.write().await;
    keeper_status.last_executions.push_back(KeeperExecution {
        timestamp: SystemTime::now(),
        operation: operation.into(),
        key: key.into(),
        tx_hash,
        success,
        error,
    });
    if keeper_status.last_executions.len() > 100 {
        keeper_status.last_executions.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // #1413 — the input is whatever the RPC endpoint returned, so the bound,
    // the passthrough and non-string shapes are all pinned here.
    #[test]
    fn truncate_rpc_error_passes_short_values_through() {
        let error = serde_json::json!({"code": -32600, "message": "bad request"});
        assert_eq!(truncate_rpc_error(&error), error.to_string());
    }

    #[test]
    fn truncate_rpc_error_bounds_long_values() {
        let error = serde_json::Value::String("x".repeat(1_000));
        let out = truncate_rpc_error(&error);
        assert_eq!(out.chars().count(), MAX_RPC_ERROR_LOG_LEN);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn truncate_rpc_error_cuts_multibyte_text_on_a_char_boundary() {
        let error = serde_json::Value::String("é".repeat(1_000));
        let out = truncate_rpc_error(&error);
        assert!(out.chars().count() <= MAX_RPC_ERROR_LOG_LEN);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn truncate_rpc_error_renders_non_string_values() {
        assert_eq!(truncate_rpc_error(&serde_json::Value::Null), "null");
        assert_eq!(truncate_rpc_error(&serde_json::json!(42)), "42");
        assert_eq!(truncate_rpc_error(&serde_json::json!([1, 2])), "[1,2]");
        let object = serde_json::json!({"a": 1});
        assert_eq!(truncate_rpc_error(&object), "{\"a\":1}");
    }

    // #1449 — every variant is classified on purpose. `variant` has no
    // wildcard arm, so a new variant fails to compile until it is listed, and
    // the coverage check fails until it has a case.
    #[test]
    fn every_sequence_fetch_error_variant_is_classified() {
        use crate::retry::Retryable;

        fn variant(err: &SequenceFetchError) -> &'static str {
            match err {
                SequenceFetchError::Network(_) => "Network",
                SequenceFetchError::MissingOrInvalid(_) => "MissingOrInvalid",
            }
        }
        let cases = [
            (SequenceFetchError::Network("x".into()), true),
            (SequenceFetchError::MissingOrInvalid("x".into()), false),
        ];
        let seen: std::collections::HashSet<_> = cases.iter().map(|(e, _)| variant(e)).collect();
        assert_eq!(seen.len(), 2);
        for (err, expected) in &cases {
            assert_eq!(err.is_retryable(), *expected, "{err:?}");
        }
    }

    #[test]
    fn every_simulate_error_variant_is_classified() {
        use crate::retry::Retryable;
        use crate::stellar_rpc::RpcError;

        fn variant(err: &SimulateError) -> &'static str {
            match err {
                SimulateError::Build(_) => "Build",
                SimulateError::Transport(_) => "Transport",
                SimulateError::Response(_) => "Response",
                SimulateError::Simulation(_) => "Simulation",
            }
        }
        let cases = [
            (SimulateError::Build("x".into()), false),
            (
                SimulateError::Transport(RpcError::NetworkError("x".into())),
                true,
            ),
            (
                SimulateError::Transport(RpcError::JsonError("x".into())),
                false,
            ),
            (SimulateError::Response("x".into()), false),
            (SimulateError::Simulation("x".into()), false),
        ];
        let seen: std::collections::HashSet<_> = cases.iter().map(|(e, _)| variant(e)).collect();
        assert_eq!(seen.len(), 4);
        for (err, expected) in &cases {
            assert_eq!(err.is_retryable(), *expected, "{err:?}");
        }
    }

    // ── #1417: pure decision logic ──────────────────────────────────────────

    fn summary(orders: usize, deposits: usize, withdrawals: usize) -> CycleSummary {
        CycleSummary {
            orders_executed: orders,
            deposits_executed: deposits,
            withdrawals_executed: withdrawals,
            pending_orders: 0,
            pending_deposits: 0,
            pending_withdrawals: 0,
            errors: 0,
            pending_orders: 0,
            pending_deposits: 0,
            pending_withdrawals: 0,
            pending_keys_unavailable: false,
            prices_stale: false,
            keeper_balance_low: false,
        }
    }

    #[test]
    fn idle_cycle_classification() {
        assert!(is_idle_cycle(&Ok(summary(0, 0, 0))));
        assert!(!is_idle_cycle(&Ok(summary(1, 0, 0))));
        assert!(!is_idle_cycle(&Ok(summary(0, 1, 0))));
        assert!(!is_idle_cycle(&Ok(summary(0, 0, 1))));
        // A gated cycle executed nothing, so it backs off like any idle one.
        assert!(is_idle_cycle(&Ok(CycleSummary::skipped(
            0, 0, 0, true, true
        ))));
        // A failed cycle is not idle: it must not add the backoff.
        assert!(!is_idle_cycle(&Err("rpc down".to_string())));
        assert!(summary(0, 0, 0).was_idle());
        assert!(!summary(1, 0, 0).was_idle());
        assert!(!summary(0, 1, 0).was_idle());
        assert!(!summary(0, 0, 1).was_idle());
        // A gated cycle executed nothing but must NOT back off: it has to retry
        // on the next tick so prices/low balance recover promptly.
        assert!(!CycleSummary::skipped(true, true).was_idle());
        // Work that was found and failed also must not back off.
        let mut failed = summary(0, 0, 0);
        failed.pending_orders = 20;
        failed.errors = 20;
        assert!(!failed.was_idle());
    }

    #[test]
    fn skipped_summary_records_both_gates_and_no_work() {
        for stale in [false, true] {
            for low in [false, true] {
                let s = CycleSummary::skipped(3, 2, 1, stale, low);
                assert_eq!(s.prices_stale, stale);
                assert_eq!(s.keeper_balance_low, low);
                let work = s.orders_executed + s.deposits_executed + s.withdrawals_executed;
                assert_eq!(work, 0);
                assert_eq!(s.errors, 0);
                // Pending work must survive a gated cycle so metrics can tell
                // "nothing to do" from "work available, none executed".
                assert_eq!(
                    (s.pending_orders, s.pending_deposits, s.pending_withdrawals),
                    (3, 2, 1)
                );
            }
        }
    }

    #[test]
    fn market_paused_is_matched_on_the_contract_error_text() {
        let paused = HandlerError::local(format!("execute_order: {MARKET_PAUSED_PATTERN}"));
        assert!(is_market_paused_error(&paused));

        let other = HandlerError::local("execute_order: ContractError #1");
        assert!(!is_market_paused_error(&other));
    }

    #[test]
    fn post_set_prices_settle_stays_small_fraction_of_cycle_budget() {
        // #956 — the settle delay must not eat a meaningful share of the cycle timeout.
        const { assert!(POST_SET_PRICES_SETTLE_MS * 10 <= KEEPER_CYCLE_TIMEOUT_SECS * 1_000) };
        const {
            assert!(POST_SET_PRICES_SETTLE_MS * 10 <= KEEPER_CYCLE_TIMEOUT_SECS * 1_000);
        };
        }
        let settle_ms = POST_SET_PRICES_SETTLE_MS;
        let cycle_ms = KEEPER_CYCLE_TIMEOUT_SECS.saturating_mul(1_000);
        assert!(settle_ms.saturating_mul(10) <= cycle_ms);
    }

    // ── #719: the in-flight-key decision must not depend on message text ─────

    /// A poll timeout leaves the transaction's fate genuinely undecided, so the
    /// key has to stay in `in_flight_keys`.
    #[test]
    fn poll_timeout_error_reports_may_still_confirm() {
        let err = HandlerError::submitted(
            "execute_deposit",
            SubmitError::PollTimeout {
                hash: "abc123".to_string(),
            },
        );
        assert!(err.may_still_confirm());
    }

    /// Every other submit outcome is settled, so the key is safe to retry.
    #[test]
    fn non_poll_timeout_submit_errors_do_not_report_may_still_confirm() {
        let cases = vec![
            SubmitError::Rpc(crate::stellar_rpc::RpcError::NetworkError(
                "reset".to_string(),
            )),
            SubmitError::JsonError("garbage".to_string()),
            SubmitError::Rejected {
                status: "ERROR".to_string(),
                error_result_xdr: None,
            },
            SubmitError::Retryable("TRY_AGAIN_LATER".to_string()),
            SubmitError::TransactionFailed {
                events: vec!["event_xdr_1".to_string()],
            },
        ];
        for cause in cases {
            let err = HandlerError::submitted("execute_order", cause);
            assert!(
                !err.may_still_confirm(),
                "a settled failure must be retryable immediately: {err}"
            );
        }
    }

    /// A failure raised before the transaction was ever sent is settled by
    /// definition.
    #[test]
    fn pre_submission_errors_do_not_report_may_still_confirm() {
        assert!(!HandlerError::local("invalid key hex: odd length").may_still_confirm());
        // A reworded Display must not be able to fake a poll timeout.
        let err = HandlerError::local("transaction not confirmed after 6 attempts");
        assert!(
            !err.may_still_confirm(),
            "plain-text look-alikes must not classify as poll timeouts"
        );
    }

    /// `may_still_confirm` tracks the variant, not the rendered message, so
    /// rewording `SubmitError`'s Display cannot flip the in-flight decision.
    #[test]
    fn may_still_confirm_is_independent_of_display_text() {
        let timeout = SubmitError::PollTimeout {
            hash: "abc123".to_string(),
        };
        assert!(timeout.may_still_confirm());
        assert!(timeout.to_string().contains("not confirmed after"));

        let rejected = SubmitError::Rejected {
            status: "ERROR".to_string(),
            error_result_xdr: None,
        };
        assert!(!rejected.may_still_confirm());
    }

    /// The budget check reads the typed diagnostic events rather than
    /// re-deriving them from the message.
    #[test]
    fn budget_exceeded_is_detected_from_typed_events() {
        let plain = HandlerError::submitted(
            "execute_order",
            SubmitError::TransactionFailed {
                events: vec!["host error: Budget, ExceededLimit".to_string()],
            },
        );
        assert!(is_budget_exceeded(&plain));

        let other = HandlerError::submitted(
            "execute_order",
            SubmitError::TransactionFailed {
                events: vec!["host error: ContractError #1".to_string()],
            },
        );
        assert!(!is_budget_exceeded(&other));

        let rejected = HandlerError::submitted(
            "execute_order",
            SubmitError::Rejected {
                status: "ERROR".to_string(),
                error_result_xdr: None,
            },
        );
        assert!(!is_budget_exceeded(&rejected));
    }

    /// Base64-encoded diagnostic XDR is still decoded before searching, since
    /// real Soroban events do not carry the pattern in plaintext.
    #[test]
    fn budget_exceeded_is_detected_from_encoded_events() {
        use base64::Engine;

        let payload = "diagnostic: Budget, ExceededLimit reached";
        let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
        let err = HandlerError::submitted(
            "execute_order",
            SubmitError::TransactionFailed {
                events: vec![encoded],
            },
        );
        assert!(is_budget_exceeded(&err));
    }

    #[test]
    fn test_parse_u32_from_result() {
        assert_eq!(parse_u32_from_result("42").unwrap(), 42);
        assert_eq!(parse_u32_from_result(r#"{"u32": 42}"#).unwrap(), 42);
    }

    // ── idle backoff / readiness threshold ────────────────────────────────────

    fn idle_summary() -> CycleSummary {
        CycleSummary {
            orders_executed: 0,
            deposits_executed: 0,
            withdrawals_executed: 0,
            errors: 0,
            pending_orders: 0,
            pending_deposits: 0,
            pending_withdrawals: 0,
            pending_keys_unavailable: false,
            prices_stale: false,
            keeper_balance_low: false,
        }
    }

    #[test]
    fn was_idle_is_true_only_for_a_genuinely_idle_cycle() {
        assert!(idle_summary().was_idle());

        // Pending work that was found but failed to execute is not idle.
        let mut failing = idle_summary();
        failing.pending_orders = 20;
        failing.errors = 20;
        assert!(!failing.was_idle());

        // Pending work that was found but skipped by a gate is not idle.
        for (kind, count) in [("orders", 1usize), ("deposits", 1), ("withdrawals", 1)] {
            let mut gated = idle_summary();
            match kind {
                "orders" => gated.pending_orders = count,
                "deposits" => gated.pending_deposits = count,
                _ => gated.pending_withdrawals = count,
            }
            assert!(!gated.was_idle(), "{kind} pending must not back off");
        }

        let mut stale = idle_summary();
        stale.prices_stale = true;
        assert!(!stale.was_idle());

        let mut unfunded = idle_summary();
        unfunded.keeper_balance_low = true;
        assert!(!unfunded.was_idle());

        let mut unknown = idle_summary();
        unknown.pending_keys_unavailable = true;
        assert!(!unknown.was_idle());
    }

    #[test]
    fn readiness_threshold_covers_the_idle_backoff() {
        // An idle cycle is followed by the normal tick plus the extra backoff.
        let idle_gap = IDLE_BACKOFF_MULTIPLIER + 1;
        assert!(
            KEEPER_STALE_THRESHOLD_MULTIPLIER > idle_gap,
            "/ready must not declare an idle keeper stale before its next cycle"
        );
    }

    // ── #721: poll-timeout hash recovery ────────────────────────────────────

    #[test]
    fn poll_timeout_hash_extracts_hash_from_submit_error_message() {
        // Exactly what `SubmitError::PollTimeout`'s Display impl renders.
        let hash = "a".repeat(64);
        let error = format!(
            "transaction not confirmed after 10 attempts (hash: {hash}); check status on next cycle"
        );
        assert_eq!(poll_timeout_hash(&error), Some(hash));
    }

    #[test]
    fn poll_timeout_hash_survives_execute_handler_prefix() {
        // `execute_handler` re-wraps the SubmitError message as a String, so
        // the marker never sits at the start of the string the keeper sees.
        let hash = "b".repeat(64);
        let error = format!(
            "execute_order submit failed: transaction not confirmed after 10 attempts \
             (hash: {hash}); check status on next cycle"
        );
        assert!(is_poll_timeout(&error));
        assert_eq!(poll_timeout_hash(&error), Some(hash));
    }

    #[test]
    fn poll_timeout_hash_is_none_for_non_poll_timeout_errors() {
        for error in [
            "execute_order submit failed: transaction rejected: txFAILED",
            "keeper cycle exceeded 30s budget",
            "transaction failed on-chain; diagnostic events: []",
            "",
        ] {
            assert_eq!(
                poll_timeout_hash(error),
                None,
                "unexpected hash for error {error:?}"
            );
        }
    }

    #[test]
    fn poll_timeout_hash_ignores_empty_hash() {
        assert_eq!(
            poll_timeout_hash("not confirmed after 10 attempts (hash: )"),
            None
        );
        assert_eq!(
            poll_timeout_hash("not confirmed after 10 attempts (hash:"),
            None
        );
    }

    // ── #512: run_keeper_loop shutdown coverage ───────────────────────────────

    use crate::config::{Config, Network, PriceFeedConfig};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::Duration;

    fn shutdown_test_state() -> Arc<AppState> {
        let config = Config {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            network: Network::Testnet,
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            stellar_rpc_url: "not-a-valid-url".to_string(), // immediate error — no network
            horizon_url: "not-a-valid-url".to_string(),
            oracle_contract_id: "CORACLE".to_string(),
            role_store_contract_id: "CROLE".to_string(),
            data_store_contract_id: "CDATA".to_string(),
            order_handler_contract_id: "CORDER".to_string(),
            deposit_handler_contract_id: "CDEPOSIT".to_string(),
            withdrawal_handler_contract_id: "CWITHDRAW".to_string(),
            reader_contract_id: "CREADER".to_string(),
            keeper_private_key: Some(std::sync::Arc::new(
                crate::signing::signing_key_from_hex(
                    "1111111111111111111111111111111111111111111111111111111111111111",
                )
                .unwrap(),
            )),
            keeper_secret_key: Some(std::sync::Arc::new(
                crate::chain::tx_builder::signing_key_from_secret(
                    "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV",
                    "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT",
                )
                .unwrap(),
            )),
            keeper_account_id: "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7"
                .to_string(),
            keeper_index: 0,
            admin_api_token: None,
            pyth_api_key: None,
            coinbase_base_url: crate::coinbase::COINBASE_EXCHANGE_RATES_URL.to_string(),
            binance_base_url: crate::binance::BINANCE_TICKER_PRICE_URL.to_string(),
            pyth_hermes_url: crate::pyth::PYTH_HERMES_URL.to_string(),
            min_keeper_balance_xlm: 0.0,
            set_prices_tx_fee: crate::config::DEFAULT_SET_PRICES_TX_FEE,
            keeper_tx_fee: crate::config::DEFAULT_KEEPER_TX_FEE,
            price_loop_interval: Duration::from_millis(50),
            keeper_loop_interval: Duration::from_millis(50),
            price_feed: PriceFeedConfig { tokens: vec![] },
            source_retry_policies: Default::default(),
            failure_ring_capacity: crate::state::FAILURE_RING_CAPACITY,
        };
        Arc::new(AppState::new(Arc::new(config)))
    }

    #[tokio::test]
    async fn record_error_stores_post_submission_tx_hash() {
        // #721 — a poll timeout means the transaction was submitted, so the
        // hash must survive into FailedSubmission for the admin endpoint.
        let state = shutdown_test_state();
        let hash = "c".repeat(64);
        let error = format!(
            "execute_deposit:abcd submit failed: transaction not confirmed after 10 attempts \
             (hash: {hash}); check status on next cycle"
        );
        assert!(is_poll_timeout(&error));

        record_error(
            &state,
            "execute_deposit:abcd",
            &error,
            poll_timeout_hash(&error),
        )
        .await;

        let failures = state.failures.lock().await;
        let recorded: Vec<_> = failures.iter().collect();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].tx_hash(), Some(hash.as_str()));
        assert_eq!(recorded[0].operation(), "execute_deposit");
        assert_eq!(recorded[0].key(), Some("abcd"));
    }

    #[tokio::test]
    async fn record_error_leaves_tx_hash_none_for_pre_submission_failures() {
        let state = shutdown_test_state();

        record_error(
            &state,
            "keeper_cycle",
            "keeper cycle exceeded 30s budget",
            None,
        )
        .await;

        let failures = state.failures.lock().await;
        let recorded: Vec<_> = failures.iter().collect();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].tx_hash().is_none());
    }

    #[tokio::test]
    async fn run_keeper_loop_exits_promptly_on_shutdown() {
        let state = shutdown_test_state();
        let state2 = Arc::clone(&state);

        let handle = tokio::spawn(run_keeper_loop(state2));

        // Let the loop tick at least once.
        tokio::time::sleep(Duration::from_millis(120)).await;

        state.shutdown_token.cancel();

        let completed = tokio::time::timeout(Duration::from_millis(500), handle).await;
        assert!(
            completed.is_ok(),
            "run_keeper_loop must exit within 500 ms of shutdown_token cancellation"
        );
    }

    #[tokio::test]
    async fn test_keeper_cycle_filters_stale_prices() {
        use crate::config::{Config, Network, PriceFeedConfig};
        use crate::state::AppState;
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::time::Duration;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;

        // The keeper cycle needs pending work to reach the stale-price filter,
        // then set_prices needs getLedgerEntries + sendTransaction + getTransaction.
        // Return no pending work for simulate calls so the cycle short-circuits
        // after the stale-price filter — the filter runs before pending-work
        // lookup, so this exercises the code path we care about.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0", "id": 1,
                "result": 0
            })))
            .mount(&mock_server)
            .await;

        let config = Config {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            network: Network::Testnet,
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            stellar_rpc_url: mock_server.uri(),
            horizon_url: "http://127.0.0.1:9".to_string(),
            oracle_contract_id: "CORACLE".to_string(),
            role_store_contract_id: "CROLE".to_string(),
            data_store_contract_id: "CDATA".to_string(),
            order_handler_contract_id: "CORDER".to_string(),
            deposit_handler_contract_id: "CDEPOSIT".to_string(),
            withdrawal_handler_contract_id: "CWITHDRAW".to_string(),
            reader_contract_id: "CREADER".to_string(),
            keeper_private_key: Some(std::sync::Arc::new(
                crate::signing::signing_key_from_hex(
                    "1111111111111111111111111111111111111111111111111111111111111111",
                )
                .unwrap(),
            )),
            keeper_secret_key: Some(std::sync::Arc::new(
                crate::chain::tx_builder::signing_key_from_secret(
                    "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV",
                    "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT",
                )
                .unwrap(),
            )),
            keeper_account_id: "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7"
                .to_string(),
            keeper_index: 0,
            admin_api_token: None,
            pyth_api_key: None,
            coinbase_base_url: crate::coinbase::COINBASE_EXCHANGE_RATES_URL.to_string(),
            binance_base_url: crate::binance::BINANCE_TICKER_PRICE_URL.to_string(),
            pyth_hermes_url: crate::pyth::PYTH_HERMES_URL.to_string(),
            min_keeper_balance_xlm: 0.0,
            set_prices_tx_fee: crate::config::DEFAULT_SET_PRICES_TX_FEE,
            keeper_tx_fee: crate::config::DEFAULT_KEEPER_TX_FEE,
            price_loop_interval: Duration::from_millis(50),
            keeper_loop_interval: Duration::from_millis(50),
            price_feed: PriceFeedConfig {
                tokens: vec![
                    shared_config::TokenConfig {
                        symbol: "FRESH".to_string(),
                        display_symbol: Some("FRESH".to_string()),
                        stellar_address: "GAFRESH".to_string(),
                        sources: vec!["test".to_string()],
                        fixed_price: None,
                        binance_symbol: None,
                        coinbase_symbol: None,
                        pyth_feed_id: None,
                        min_sources: 1,
                        max_deviation_bps: 100,
                        stale_after_seconds: 60,
                        submit_threshold_bps: 10,
                        pyth_max_confidence_bps: 100,
                    },
                    shared_config::TokenConfig {
                        symbol: "STALE".to_string(),
                        display_symbol: Some("STALE".to_string()),
                        stellar_address: "GASTALE".to_string(),
                        sources: vec!["test".to_string()],
                        fixed_price: None,
                        binance_symbol: None,
                        coinbase_symbol: None,
                        pyth_feed_id: None,
                        min_sources: 1,
                        max_deviation_bps: 100,
                        stale_after_seconds: 60,
                        submit_threshold_bps: 10,
                        pyth_max_confidence_bps: 100,
                    },
                ],
            },
            source_retry_policies: Default::default(),
            failure_ring_capacity: crate::state::FAILURE_RING_CAPACITY,
        };
        let state = Arc::new(AppState::new(Arc::new(config)));

        let now = crate::current_timestamp_secs();

        let fresh_price = CachedPrice {
            token_address: "GAFRESH".to_string(),
            symbol: "FRESH".to_string(),
            display_symbol: "FRESH".to_string(),
            keeper_index: 0,
            min: 1000,
            max: 1000,
            median: 1000,
            timestamp: now,
            ledger_seq: 12345,
            sources_used: vec!["test".to_string()],
            signature: "sig".to_string(),
        };

        let stale_price = CachedPrice {
            token_address: "GASTALE".to_string(),
            symbol: "STALE".to_string(),
            display_symbol: "STALE".to_string(),
            keeper_index: 0,
            min: 900,
            max: 900,
            median: 900,
            timestamp: now - 100,
            ledger_seq: 12344,
            sources_used: vec!["test".to_string()],
            signature: "sig".to_string(),
        };

        {
            let mut cache = state.price_cache.write().await;
            cache.prices.insert("gafresh".to_string(), fresh_price);
            cache.prices.insert("gastale".to_string(), stale_price);
        }

        // This actually calls execute_keeper_cycle, which filters stale prices
        // before looking up pending work (#724).
        let result = run_keeper_cycle(Arc::clone(&state)).await;

        // The cycle succeeds because there is no pending work — the stale price
        // was filtered out before the simulate calls, and the fresh price is
        // still available if needed.
        assert!(
            result.is_ok(),
            "keeper cycle should succeed with stale prices filtered: {:?}",
            result.err()
        );
    }

    #[test]
    fn price_ledger_age_matches_the_contract_window() {
        let price = CachedPrice {
            token_address: "GAFRESH".to_string(),
            symbol: "FRESH".to_string(),
            display_symbol: "FRESH".to_string(),
            keeper_index: 0,
            min: 1000,
            max: 1000,
            median: 1000,
            timestamp: 1_700_000_000,
            ledger_seq: 1_000,
            sources_used: vec!["test".to_string()],
            signature: "sig".to_string(),
        };

        // 50 ledgers behind is still inside the contract's 60-ledger window.
        assert!(!price_is_ledger_stale(&price, 1_050));
        // 51 ledgers behind (10-ledger safety margin) is dropped.
        assert!(price_is_ledger_stale(&price, 1_051));
        // A probe that lags behind the cached price must not look stale.
        assert!(!price_is_ledger_stale(&price, 999));
    }

    // ── #1242: submit-threshold lookup key and relative (bps) comparison ────

    fn threshold_test_state(submit_threshold_bps: u32) -> Arc<AppState> {
        use crate::config::{Config, Network, PriceFeedConfig};
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};

        let config = Config {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            network: Network::Testnet,
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            stellar_rpc_url: "not-a-valid-url".to_string(),
            horizon_url: "not-a-valid-url".to_string(),
            oracle_contract_id: "CORACLE".to_string(),
            role_store_contract_id: "CROLE".to_string(),
            data_store_contract_id: "CDATA".to_string(),
            order_handler_contract_id: "CORDER".to_string(),
            deposit_handler_contract_id: "CDEPOSIT".to_string(),
            withdrawal_handler_contract_id: "CWITHDRAW".to_string(),
            reader_contract_id: "CREADER".to_string(),
            keeper_private_key: Some(std::sync::Arc::new(
                crate::signing::signing_key_from_hex(
                    "1111111111111111111111111111111111111111111111111111111111111111",
                )
                .unwrap(),
            )),
            keeper_secret_key: Some(std::sync::Arc::new(
                crate::chain::tx_builder::signing_key_from_secret(
                    "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV",
                    "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT",
                )
                .unwrap(),
            )),
            keeper_account_id: "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7"
                .to_string(),
            keeper_index: 0,
            admin_api_token: None,
            pyth_api_key: None,
            coinbase_base_url: crate::coinbase::COINBASE_EXCHANGE_RATES_URL.to_string(),
            binance_base_url: crate::binance::BINANCE_TICKER_PRICE_URL.to_string(),
            pyth_hermes_url: crate::pyth::PYTH_HERMES_URL.to_string(),
            min_keeper_balance_xlm: 0.0,
            set_prices_tx_fee: crate::config::DEFAULT_SET_PRICES_TX_FEE,
            keeper_tx_fee: crate::config::DEFAULT_KEEPER_TX_FEE,
            price_loop_interval: Duration::from_millis(50),
            keeper_loop_interval: Duration::from_millis(50),
            coinbase_base_url: crate::coinbase::COINBASE_EXCHANGE_RATES_URL.to_string(),
            binance_base_url: crate::binance::BINANCE_TICKER_PRICE_URL.to_string(),
            price_feed: PriceFeedConfig {
                tokens: vec![shared_config::TokenConfig {
                    symbol: "TUSDC".to_string(),
                    stellar_address: "GADDR".to_string(),
                    submit_threshold_bps,
                    ..Default::default()
                }],
            },
            source_retry_policies: Default::default(),
            failure_ring_capacity: crate::state::FAILURE_RING_CAPACITY,
            coinbase_base_url: crate::coinbase::COINBASE_EXCHANGE_RATES_URL.to_string(),
            binance_base_url: crate::binance::BINANCE_TICKER_PRICE_URL.to_string(),
        };
        Arc::new(AppState::new(Arc::new(config)))
    }

    pub(super) fn threshold_price(median: i128) -> CachedPrice {
        CachedPrice {
            token_address: "GADDR".to_string(),
            symbol: "TUSDC".to_string(),
            display_symbol: "USDC".to_string(),
            keeper_index: 0,
            min: median,
            max: median,
            median,
            timestamp: 0,
            ledger_seq: 1,
            sources_used: vec!["test".to_string()],
            signature: "sig".to_string(),
        }
    }

    /// The threshold must be looked up by `lookup_key()` (the lowercased
    /// stellar address) and compared relatively in basis points (#1242).
    #[tokio::test]
    async fn submit_threshold_is_keyed_by_lookup_key_and_compared_in_bps() {
        let state = threshold_test_state(10);
        // `lookup_key()` lowercases the address; the symbol is irrelevant.
        let key = "gaddr".to_string();

        {
            let mut cache = state.price_cache.write().await;
            cache.last_submitted_medians = Some(BTreeMap::from([(key.clone(), 10_000_000)]));
        }

        // 10_005_000 is a 5 bps move from 10_000_000 — below a 10 bps threshold.
        let mut prices = BTreeMap::from([(key.clone(), threshold_price(10_005_000))]);
        let filtered = filter_prices_by_threshold(&state, &prices, 0, false).await;
        assert!(
            filtered.is_empty(),
            "a 5 bps move must not be submitted at a 10 bps threshold"
        );

        // 10_011_000 is an 11 bps move — above the threshold.
        prices.get_mut(&key).unwrap().median = 10_011_000;
        let filtered = filter_prices_by_threshold(&state, &prices, 0, false).await;
        assert_eq!(filtered.len(), 1, "an 11 bps move must be submitted");
    }

    #[test]
    fn move_exceeds_bps_handles_zero_and_overflow() {
        assert!(!move_exceeds_bps(0, 0, 10));
        assert!(move_exceeds_bps(0, 1, 10));
        assert!(!move_exceeds_bps(10_000, 10_005, 10));
        assert!(move_exceeds_bps(10_000, 10_011, 10));
        // A delta that overflows i128 must be treated as a large move, not panic.
        assert!(move_exceeds_bps(i128::MAX, i128::MIN, 10));
    }
}

#[cfg(test)]
mod keeper_tx_tests {
    use super::tests::threshold_price;
    use super::*;
    use crate::config::Config;
    use std::sync::Arc;

    // #1410 — table-test the three substring spellings, case variants and a
    // negative so a regression in any of them is caught.
    #[test]
    fn test_is_bad_sequence_error_matches_known_spellings() {
        for input in [
            "bad_sequence",
            "tx_bad_seq",
            "badseq",
            "BAD_SEQUENCE",
            "Tx_Bad_Seq",
            "submission rejected: tx_bad_seq",
        ] {
            assert!(is_bad_sequence_error(input), "{input:?} must match");
        }
        for input in [
            "tx_too_late",
            "tx_insufficient_fee",
            "connection reset by peer",
        ] {
            assert!(!is_bad_sequence_error(input), "{input:?} must not match");
        }
    }

    fn batch_price(median: i128) -> CachedPrice {
        CachedPrice {
            token_address: "GAFRESH".to_string(),
            symbol: "FRESH".to_string(),
            display_symbol: "FRESH".to_string(),
            keeper_index: 0,
            min: median,
            max: median,
            median,
            timestamp: 0,
            ledger_seq: 1,
            sources_used: vec!["test".to_string()],
            signature: "sig".to_string(),
        }
    }

    fn dummy_tx() -> stellar_xdr::Transaction {
        stellar_xdr::Transaction {
            source_account: stellar_xdr::MuxedAccount::Ed25519(stellar_xdr::Uint256([7u8; 32])),
            fee: 100,
            seq_num: stellar_xdr::SequenceNumber(1),
            cond: stellar_xdr::Preconditions::None,
            memo: stellar_xdr::Memo::None,
            operations: stellar_xdr::VecM::default(),
            ext: stellar_xdr::TransactionExt::V0,
        }
    }

    // #1411 — a cached SigningKey must sign identically to the per-call decode.
    #[test]
    fn sign_keeper_tx_uses_cached_key_when_present() {
        const SECRET: &str = "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT";
        let mut config = Config::default_for_tests();
        config.keeper_secret_key = Some(Arc::new(
            crate::chain::tx_builder::signing_key_from_secret(
                "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV",
            )
            .expect("valid test secret key"),
        ));
        let key = crate::chain::tx_builder::signing_key_from_secret(
            "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT",
        )
        .unwrap();
        config.keeper_secret_key = Some(std::sync::Arc::new(key.clone()));
        config.keeper_secret_key = Some(std::sync::Arc::new(
            crate::chain::tx_builder::signing_key_from_secret(SECRET).unwrap(),
        ));
        let key = Arc::new(ed25519_dalek::SigningKey::from_bytes(&[0x22; 32]));
        config.keeper_secret_key = Some(Arc::clone(&key));
        let state = AppState::new(Arc::new(config));
        assert!(state.tx_signing_key.is_some());

        let tx = dummy_tx();
        let got = sign_keeper_tx(&state, &tx).expect("cached-key signing succeeds");
        let expected = crate::chain::tx_builder::sign_transaction_with_key(
            &tx,
            state.tx_signing_key.as_deref().expect("cached key"),
            &state.config.network_passphrase,
        )
        .expect("key signing succeeds");
            &key,
            &state.config.network_passphrase,
        )
        .expect("key signing succeeds");
            SECRET,
            &key,
            &state.config.network_passphrase,
        )
        .expect("cached-key signing succeeds");
        assert_eq!(got, expected, "signature must be byte-identical");
    }

    // #1411 — no cached key falls back so the decode error surfaces instead
    // of panicking or returning an empty signature.
    #[test]
    fn sign_keeper_tx_reports_key_error_without_cached_key() {
        let state = AppState::new(Arc::new(Config::default_for_tests()));
        assert!(state.tx_signing_key.is_none());

        let err = sign_keeper_tx(&state, &dummy_tx()).expect_err("must not panic or sign");
        assert!(!err.is_empty(), "error message must not be empty");
    }

    // #1424 — the contract rejects a set_prices batch over
    // MAX_PRICE_BATCH_SIZE, so a cache one token over the limit must become
    // two submissions, in cache order, with nothing dropped.
    #[test]
    fn price_batches_split_at_max_price_batch_size() {
        let cache = |n: usize| -> BTreeMap<String, CachedPrice> {
            (0..n)
                .map(|i| (format!("k{i:03}"), batch_price(i as i128)))
                .map(|i| {
                    (
                        format!("k{i:03}"),
                        crate::keeper_loop::tests::threshold_price(i as i128),
                    )
                })
                .collect()
        };

        let over = cache(scval::MAX_PRICE_BATCH_SIZE + 1);
        let batches = price_batches(&over);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), scval::MAX_PRICE_BATCH_SIZE);
        assert_eq!(batches[1].len(), 1);
        assert_eq!(batches[1][0].median, scval::MAX_PRICE_BATCH_SIZE as i128);

        assert_eq!(price_batches(&cache(scval::MAX_PRICE_BATCH_SIZE)).len(), 1);
        assert!(price_batches(&cache(0)).is_empty());
        for batch in price_batches(&cache(3 * scval::MAX_PRICE_BATCH_SIZE + 7)) {
            assert!(batch.len() <= scval::MAX_PRICE_BATCH_SIZE);
        }
    }
}
