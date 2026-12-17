use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// Compile-time build identity injected by `build.rs`.
///
/// The version from `Cargo.toml` alone identifies nothing while the workspace
/// has no release tags, so the commit and compiler are included as well.
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_COMMIT: &str = env!("GIT_SHA");
pub const BUILD_RUSTC: &str = env!("RUSTC_VERSION");

/// Cumulative latency bucket upper bounds, in seconds, matching the `if`
/// ladder in `record_http_request_duration`. Includes a sub-millisecond
/// (`0.0005` s = 500 µs) bucket for fast in-memory routes (#1538). The trailing
/// `+Inf` slot counts every request for the route, so its length matches
/// `Counters::http_request_duration_buckets`.
const HTTP_DURATION_BUCKETS: [&str; 8] =
    ["0.0005", "0.01", "0.05", "0.1", "0.25", "0.5", "1", "+Inf"];

/// Bucket upper bounds for `oracle_price_cycle_duration_seconds_histogram`.
/// Budget is 1 s; buckets capture sub-second cycles up to the 60 s tail
/// that is the subject of the open latency investigation.
const PRICE_CYCLE_BUCKETS: [f64; 8] = [0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];

/// Bucket upper bounds for `oracle_keeper_cycle_duration_seconds_histogram`.
/// Budget is ~25 s; buckets capture normal runs and the 50 s timeout tail.
const KEEPER_CYCLE_BUCKETS: [f64; 6] = [1.0, 2.5, 5.0, 10.0, 25.0, 50.0];

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct HttpRouteLabels {
    pub route: String,
    pub method: String,
    pub status_class: String,
}

/// Label set for the per-source token counters.
///
/// Ordering is derived so this can key a `BTreeMap` without pulling in a
/// hash-map hasher. The label set is bounded by
/// (configured tokens × configured sources) — see
/// `record_token_source_fetch_failure` for the cardinality argument.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct TokenSourceLabels {
    pub symbol: String,
    pub token: String,
    pub source: String,
}

/// All price-cycle and keeper-cycle counters, held behind a single mutex.
///
/// These fields used to be independent `AtomicU64`s, each updated with its
/// own `Relaxed` store/fetch_add. A recording call touching several of them
/// (e.g. `record_price_cycle` bumping the cycle count, latency, and both
/// token-fetch totals) was therefore not atomic as a group: a concurrent
/// reader could observe some fields from the new cycle and some from the
/// old one. Grouping them behind one mutex makes every `record_*` call a
/// single critical section, so readers always see one consistent
/// generation (resolves #599).
#[derive(Debug, Default)]
struct Counters {
    price_cycle_count: u64,
    price_cycle_latency_ms: u64,
    token_fetch_ok: u64,
    token_fetch_failures: u64,
    keeper_cycle_count: u64,
    keeper_cycle_latency_ms: u64,
    orders_executed: u64,
    deposits_executed: u64,
    withdrawals_executed: u64,
    /// Pending counts recorded from the latest keeper cycle, rather than
    /// scraped out of `AppState` at scrape time (#1267).
    keeper_cycle_pending_orders: usize,
    keeper_cycle_pending_deposits: usize,
    keeper_cycle_pending_withdrawals: usize,
    /// Cycles that had pending work but executed none of it — the single
    /// most useful keeper alert.
    keeper_cycle_all_failed_total: u64,
    submit_failures: u64,
    keeper_balance_low_count: u64,
    prices_stale_count: u64,
    /// Mirrors the `oracle_last_cycle_metrics_update` Prometheus gauge: only
    /// price/keeper cycle (and cycle-adjacent source) events advance it.
    last_cycle_metrics_update: u64,
    http_requests_in_flight: u64,
    http_requests_total: BTreeMap<HttpRouteLabels, u64>,
    http_request_duration_buckets: BTreeMap<String, [u64; 8]>,
    http_request_duration_sum: BTreeMap<String, f64>,
    http_auth_failures_total: BTreeMap<String, u64>,
    // Histogram fields for price-cycle duration.
    // Bucket array length = PRICE_CYCLE_BUCKETS.len() + 1 (+Inf slot).
    price_cycle_duration_buckets: [u64; 9],
    price_cycle_duration_sum: f64,
    // Histogram fields for keeper-cycle duration.
    // Bucket array length = KEEPER_CYCLE_BUCKETS.len() + 1 (+Inf slot).
    keeper_cycle_duration_buckets: [u64; 7],
    keeper_cycle_duration_sum: f64,
}

#[derive(Debug, Default)]
pub struct Metrics {
    /// Every cycle counter, behind one mutex so a single `record_*` call is
    /// observed by readers as one consistent generation (#599).
    counters: Mutex<Counters>,
    token_source_fetch_failures: Mutex<BTreeMap<TokenSourceLabels, u64>>,
    token_source_outlier_rejections: Mutex<BTreeMap<TokenSourceLabels, u64>>,
    /// Sources that returned a price for each symbol in the latest price
    /// cycle (#1467), so "down to two sources" is alertable.
    token_sources_available: Mutex<BTreeMap<String, usize>>,
    /// Per-token staleness flag (1 = stale, 0 = fresh) for monitoring
    /// dashboards (#1615). Updated every price cycle from the cached price age
    /// versus the token's `stale_after_seconds` threshold.
    token_price_stale: Mutex<BTreeMap<String, u8>>,
}

#[derive(Debug, Serialize)]
pub struct MetricsResponse {
    pub price_cycle_count: u64,
    pub price_cycle_latency_ms: u64,
    pub token_fetch_ok: u64,
    pub token_fetch_failures: u64,
    pub keeper_cycle_count: u64,
    pub keeper_cycle_latency_ms: u64,
    pub orders_executed: u64,
    pub deposits_executed: u64,
    pub withdrawals_executed: u64,
    pub submit_failures: u64,
    pub keeper_balance_low_count: u64,
    pub prices_stale_count: u64,
    /// Timestamp of the last price/keeper cycle metrics update. Named to match
    /// the `oracle_last_cycle_metrics_update` Prometheus gauge; HTTP request
    /// and auth metrics deliberately do not advance it.
    pub last_cycle_metrics_update: u64,
}

/// What a single keeper cycle did, as reported by the keeper loop.
///
/// Grouped into a struct rather than passed as seven positional arguments so
/// the two `bool` flags cannot be transposed at a call site — a swapped pair
/// would silently attribute a low-balance cycle as a stale-price one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeeperCycleTally {
    pub orders: usize,
    pub deposits: usize,
    pub withdrawals: usize,
    pub pending_orders: usize,
    pub pending_deposits: usize,
    pub pending_withdrawals: usize,
    pub errors: usize,
    pub keeper_balance_low: bool,
    pub prices_stale: bool,
}

impl KeeperCycleTally {
    /// Total pending work discovered at the start of the cycle.
    pub fn pending_total(&self) -> usize {
        self.pending_orders + self.pending_deposits + self.pending_withdrawals
    }

    /// Work was available and none of it succeeded (including gated cycles).
    pub fn all_failed(&self) -> bool {
        self.pending_total() > 0 && self.orders + self.deposits + self.withdrawals == 0
    }
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn record_price_cycle(&self, latency_ms: u64, tokens_ok: usize, tokens_failed: usize) {
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        c.price_cycle_count = c.price_cycle_count.saturating_add(1);
        c.price_cycle_latency_ms = latency_ms;
        c.token_fetch_ok = c.token_fetch_ok.saturating_add(tokens_ok as u64);
        c.token_fetch_failures = c.token_fetch_failures.saturating_add(tokens_failed as u64);
        let secs = latency_ms as f64 / 1000.0;
        c.price_cycle_duration_sum += secs;
        // Cumulative histogram: increment every bucket whose upper bound >= secs,
        // so each bucket counts all observations up to and including that bound.
        // The +Inf slot (index PRICE_CYCLE_BUCKETS.len()) always gets incremented.
        for (i, &bound) in PRICE_CYCLE_BUCKETS.iter().enumerate() {
            if secs <= bound {
                c.price_cycle_duration_buckets[i] += 1;
            }
        }
        c.price_cycle_duration_buckets[PRICE_CYCLE_BUCKETS.len()] += 1;
        Self::stamp(&mut c);
    }

    pub fn record_keeper_cycle(&self, latency_ms: u64, tally: KeeperCycleTally) {
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        c.keeper_cycle_count += 1;
        c.keeper_cycle_latency_ms = latency_ms;
        c.orders_executed += tally.orders as u64;
        c.deposits_executed += tally.deposits as u64;
        c.withdrawals_executed += tally.withdrawals as u64;
        c.keeper_cycle_pending_orders = tally.pending_orders;
        c.keeper_cycle_pending_deposits = tally.pending_deposits;
        c.keeper_cycle_pending_withdrawals = tally.pending_withdrawals;
        if tally.all_failed() {
            c.keeper_cycle_all_failed_total += 1;
        }
        c.submit_failures += tally.errors as u64;
        if tally.keeper_balance_low {
            c.keeper_balance_low_count += 1;
        }
        if tally.prices_stale {
            c.prices_stale_count += 1;
        }
        let secs = latency_ms as f64 / 1000.0;
        c.keeper_cycle_duration_sum += secs;
        // Cumulative histogram: increment every bucket whose upper bound >= secs.
        for (i, &bound) in KEEPER_CYCLE_BUCKETS.iter().enumerate() {
            if secs <= bound {
                c.keeper_cycle_duration_buckets[i] += 1;
            }
        }
        c.keeper_cycle_duration_buckets[KEEPER_CYCLE_BUCKETS.len()] += 1;
        Self::stamp(&mut c);
    }

    pub fn record_submit_failure(&self) {
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        c.submit_failures += 1;
        Self::stamp(&mut c);
    }

    pub fn record_token_source_fetch_failure(&self, symbol: &str, token: &str, source: &str) {
        let labels = TokenSourceLabels {
            symbol: symbol.to_string(),
            token: token.to_string(),
            source: source.to_string(),
        };
        let mut failures = self
            .token_source_fetch_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *failures.entry(labels).or_insert(0) += 1;
        drop(failures);
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        Self::stamp(&mut c);
    }

    /// Record how many sources returned a price for `symbol` this cycle (#1467).
    pub fn set_token_sources_available(&self, symbol: &str, count: usize) {
        self.token_sources_available
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(symbol.to_string(), count);
    }

    /// Record whether `symbol`'s cached price is stale against its configured
    /// threshold (#1615).
    pub fn set_token_price_stale(&self, symbol: &str, stale: bool) {
        self.token_price_stale
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(symbol.to_string(), u8::from(stale));
    }

    pub fn record_token_source_outlier_rejection(&self, symbol: &str, token: &str, source: &str) {
        let labels = TokenSourceLabels {
            symbol: symbol.to_string(),
            token: token.to_string(),
            source: source.to_string(),
        };
        let mut rejections = self
            .token_source_outlier_rejections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *rejections.entry(labels).or_insert(0) += 1;
        drop(rejections);
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        Self::stamp(&mut c);
    }

    pub fn inc_http_in_flight(&self) {
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        c.http_requests_in_flight += 1;
    }

    pub fn dec_http_in_flight(&self) {
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        c.http_requests_in_flight = c.http_requests_in_flight.saturating_sub(1);
    }

    pub fn record_http_request(&self, route: &str, method: &str, status: u16, latency_ms: u64) {
        self.record_http_request_duration(
            route,
            method,
            status,
            std::time::Duration::from_millis(latency_ms),
        );
    }

    /// Records HTTP request counters and histogram buckets with full `Duration`
    /// precision so sub-millisecond latencies fall into `"0.0005"` (#1538).
    pub fn record_http_request_duration(
        &self,
        route: &str,
        method: &str,
        status: u16,
        latency: std::time::Duration,
    ) {
        let status_class = format!("{}xx", status / 100);
        let labels = HttpRouteLabels {
            route: route.to_string(),
            method: method.to_string(),
            status_class,
        };

        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        *c.http_requests_total.entry(labels).or_insert(0) += 1;

        let buckets = c
            .http_request_duration_buckets
            .entry(route.to_string())
            .or_insert([0; 8]);
        let latency_sec = latency.as_secs_f64();
        if latency_sec <= 0.0005 {
            buckets[0] += 1;
        }
        if latency_sec <= 0.01 {
            buckets[1] += 1;
        }
        if latency_sec <= 0.05 {
            buckets[2] += 1;
        }
        if latency_sec <= 0.10 {
            buckets[3] += 1;
        }
        if latency_sec <= 0.25 {
            buckets[4] += 1;
        }
        if latency_sec <= 0.50 {
            buckets[5] += 1;
        }
        if latency_sec <= 1.00 {
            buckets[6] += 1;
        }
        buckets[7] += 1; // +Inf

        let sum = c
            .http_request_duration_sum
            .entry(route.to_string())
            .or_insert(0.0);
        *sum += latency_sec;
    }

    pub fn record_http_auth_failure(&self, route: &str) {
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        *c.http_auth_failures_total
            .entry(route.to_string())
            .or_insert(0) += 1;
    }

    /// Stamp the last-update time as part of the same locked critical
    /// section as the counters it accompanies, instead of a separate
    /// unsynchronized atomic store.
    fn stamp(c: &mut Counters) {
        c.last_cycle_metrics_update = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
    }

    /// Test-only: seed a counter near `u64::MAX` to cover overflow behaviour.
    #[cfg(test)]
    pub fn seed_token_fetch_ok_for_tests(&self, value: u64) {
        let mut c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        c.token_fetch_ok = value;
    }

    pub fn to_response(&self) -> MetricsResponse {
        let c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        MetricsResponse {
            price_cycle_count: c.price_cycle_count,
            price_cycle_latency_ms: c.price_cycle_latency_ms,
            token_fetch_ok: c.token_fetch_ok,
            token_fetch_failures: c.token_fetch_failures,
            keeper_cycle_count: c.keeper_cycle_count,
            keeper_cycle_latency_ms: c.keeper_cycle_latency_ms,
            orders_executed: c.orders_executed,
            deposits_executed: c.deposits_executed,
            withdrawals_executed: c.withdrawals_executed,
            submit_failures: c.submit_failures,
            keeper_balance_low_count: c.keeper_balance_low_count,
            prices_stale_count: c.prices_stale_count,
            last_cycle_metrics_update: c.last_cycle_metrics_update,
        }
    }

    /// Render the Prometheus exposition, including the build identity.
    ///
    /// `network` comes from `Config`, so two accidentally co-located instances
    /// on different networks (or commits) are distinguishable from a scrape.
    pub fn to_prometheus(&self, network: &str) -> String {
        let c = self.counters.lock().unwrap_or_else(|p| p.into_inner());
        let mut output = String::new();

        output.push_str("# HELP oracle_build_info Build identity of this oracle process\n");
        output.push_str("# TYPE oracle_build_info gauge\n");
        output.push_str(&format!(
            "oracle_build_info{{version=\"{}\",commit=\"{}\",rustc=\"{}\",network=\"{}\"}} 1\n",
            escape_label_value(BUILD_VERSION),
            escape_label_value(BUILD_COMMIT),
            escape_label_value(BUILD_RUSTC),
            escape_label_value(network),
        ));

        output.push_str("# HELP oracle_price_cycles_total Total number of price cycles\n");
        output.push_str("# TYPE oracle_price_cycles_total counter\n");
        output.push_str(&format!(
            "oracle_price_cycles_total {}\n",
            c.price_cycle_count
        ));

        // Deprecated gauge — kept for one release so existing dashboards keep
        // working while operators migrate to the histogram below.
        output.push_str(
            "# HELP oracle_price_cycle_duration_seconds Last price cycle duration in seconds (deprecated; use oracle_price_cycle_duration_seconds_histogram)\n",
        );
        output.push_str("# TYPE oracle_price_cycle_duration_seconds gauge\n");
        output.push_str(&format!(
            "oracle_price_cycle_duration_seconds {}\n",
            c.price_cycle_latency_ms as f64 / 1000.0
        ));

        // Histogram: captures every cycle so p95/p99 tail latency is observable.
        let price_bucket_bounds: Vec<&str> = PRICE_CYCLE_BUCKETS
            .iter()
            .map(|b| {
                // Format as a string with enough precision, stripping trailing zeros.
                // We use a static match to keep the output clean.
                match *b {
                    0.25 => "0.25",
                    0.5 => "0.5",
                    1.0 => "1",
                    2.5 => "2.5",
                    5.0 => "5",
                    10.0 => "10",
                    30.0 => "30",
                    60.0 => "60",
                    _ => "?",
                }
            })
            .collect();
        output.push_str(
            "# HELP oracle_price_cycle_duration_seconds_histogram Price cycle duration histogram\n",
        );
        output.push_str("# TYPE oracle_price_cycle_duration_seconds_histogram histogram\n");
        for (i, bound) in price_bucket_bounds.iter().enumerate() {
            output.push_str(&format!(
                "oracle_price_cycle_duration_seconds_histogram_bucket{{le=\"{bound}\"}} {}\n",
                c.price_cycle_duration_buckets[i]
            ));
        }
        output.push_str(&format!(
            "oracle_price_cycle_duration_seconds_histogram_bucket{{le=\"+Inf\"}} {}\n",
            c.price_cycle_duration_buckets[PRICE_CYCLE_BUCKETS.len()]
        ));
        output.push_str(&format!(
            "oracle_price_cycle_duration_seconds_histogram_sum {}\n",
            c.price_cycle_duration_sum
        ));
        output.push_str(&format!(
            "oracle_price_cycle_duration_seconds_histogram_count {}\n",
            c.price_cycle_duration_buckets[PRICE_CYCLE_BUCKETS.len()]
        ));

        output.push_str("# HELP oracle_keeper_cycles_total Total number of keeper cycles\n");
        output.push_str("# TYPE oracle_keeper_cycles_total counter\n");
        output.push_str(&format!(
            "oracle_keeper_cycles_total {}\n",
            c.keeper_cycle_count
        ));

        // Deprecated gauge — kept for one release so existing dashboards keep
        // working while operators migrate to the histogram below.
        output.push_str(
            "# HELP oracle_keeper_cycle_duration_seconds Last keeper cycle duration in seconds (deprecated; use oracle_keeper_cycle_duration_seconds_histogram)\n",
        );
        output.push_str("# TYPE oracle_keeper_cycle_duration_seconds gauge\n");
        output.push_str(&format!(
            "oracle_keeper_cycle_duration_seconds {}\n",
            c.keeper_cycle_latency_ms as f64 / 1000.0
        ));

        // Histogram: captures every cycle so p95/p99 tail latency is observable.
        let keeper_bucket_bounds: Vec<&str> = KEEPER_CYCLE_BUCKETS
            .iter()
            .map(|b| match *b {
                1.0 => "1",
                2.5 => "2.5",
                5.0 => "5",
                10.0 => "10",
                25.0 => "25",
                50.0 => "50",
                _ => "?",
            })
            .collect();
        output.push_str(
            "# HELP oracle_keeper_cycle_duration_seconds_histogram Keeper cycle duration histogram\n",
        );
        output.push_str("# TYPE oracle_keeper_cycle_duration_seconds_histogram histogram\n");
        for (i, bound) in keeper_bucket_bounds.iter().enumerate() {
            output.push_str(&format!(
                "oracle_keeper_cycle_duration_seconds_histogram_bucket{{le=\"{bound}\"}} {}\n",
                c.keeper_cycle_duration_buckets[i]
            ));
        }
        output.push_str(&format!(
            "oracle_keeper_cycle_duration_seconds_histogram_bucket{{le=\"+Inf\"}} {}\n",
            c.keeper_cycle_duration_buckets[KEEPER_CYCLE_BUCKETS.len()]
        ));
        output.push_str(&format!(
            "oracle_keeper_cycle_duration_seconds_histogram_sum {}\n",
            c.keeper_cycle_duration_sum
        ));
        output.push_str(&format!(
            "oracle_keeper_cycle_duration_seconds_histogram_count {}\n",
            c.keeper_cycle_duration_buckets[KEEPER_CYCLE_BUCKETS.len()]
        ));

        output.push_str("# HELP oracle_orders_executed_total Total number of orders executed\n");
        output.push_str("# TYPE oracle_orders_executed_total counter\n");
        output.push_str(&format!(
            "oracle_orders_executed_total {}\n",
            c.orders_executed
        ));

        output
            .push_str("# HELP oracle_deposits_executed_total Total number of deposits executed\n");
        output.push_str("# TYPE oracle_deposits_executed_total counter\n");
        output.push_str(&format!(
            "oracle_deposits_executed_total {}\n",
            c.deposits_executed
        ));

        output.push_str(
            "# HELP oracle_withdrawals_executed_total Total number of withdrawals executed\n",
        );
        output.push_str("# TYPE oracle_withdrawals_executed_total counter\n");
        output.push_str(&format!(
            "oracle_withdrawals_executed_total {}\n",
            c.withdrawals_executed
        ));

        // Pending work from the most recent recorded cycle (#1267). Kept
        // alongside the out-of-band `oracle_pending_keys` gauge so an operator
        // can see the counts the cycle actually observed.
        output.push_str(
            "# HELP oracle_keeper_cycle_pending_keys Pending keys seen by the latest keeper cycle\n",
        );
        output.push_str("# TYPE oracle_keeper_cycle_pending_keys gauge\n");
        output.push_str(&format!(
            "oracle_keeper_cycle_pending_keys{{kind=\"orders\"}} {}\n",
            c.keeper_cycle_pending_orders
        ));
        output.push_str(&format!(
            "oracle_keeper_cycle_pending_keys{{kind=\"deposits\"}} {}\n",
            c.keeper_cycle_pending_deposits
        ));
        output.push_str(&format!(
            "oracle_keeper_cycle_pending_keys{{kind=\"withdrawals\"}} {}\n",
            c.keeper_cycle_pending_withdrawals
        ));

        output.push_str("# HELP oracle_keeper_cycle_all_failed_total Cycles with pending work but no successful executions\n");
        output.push_str("# TYPE oracle_keeper_cycle_all_failed_total counter\n");
        output.push_str(&format!(
            "oracle_keeper_cycle_all_failed_total {}\n",
            c.keeper_cycle_all_failed_total
        ));

        output.push_str("# HELP oracle_token_fetch_ok_total Total individual token fetch successes across all price cycles\n");
        output.push_str("# TYPE oracle_token_fetch_ok_total counter\n");
        output.push_str(&format!(
            "oracle_token_fetch_ok_total {}\n",
            c.token_fetch_ok
        ));

        output.push_str("# HELP oracle_token_fetch_failures_total Total individual token fetch failures across all price cycles\n");
        output.push_str("# TYPE oracle_token_fetch_failures_total counter\n");
        output.push_str(&format!(
            "oracle_token_fetch_failures_total {}\n",
            c.token_fetch_failures
        ));

        output.push_str("# HELP oracle_token_source_fetch_failures_total Total source fetch failures by configured token and source\n");
        output.push_str("# TYPE oracle_token_source_fetch_failures_total counter\n");
        for (labels, count) in self
            .token_source_fetch_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            output.push_str(&format!(
                "oracle_token_source_fetch_failures_total{{symbol=\"{}\",token=\"{}\",source=\"{}\"}} {}\n",
                escape_label_value(&labels.symbol),
                escape_label_value(&labels.token),
                escape_label_value(&labels.source),
                count
            ));
        }

        output.push_str("# HELP oracle_token_source_outlier_rejections_total Total times a source's price was excluded by the outlier filter, including cycles that otherwise succeeded\n");
        output.push_str("# TYPE oracle_token_source_outlier_rejections_total counter\n");
        for (labels, count) in self
            .token_source_outlier_rejections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            output.push_str(&format!(
                "oracle_token_source_outlier_rejections_total{{symbol=\"{}\",token=\"{}\",source=\"{}\"}} {}\n",
                escape_label_value(&labels.symbol),
                escape_label_value(&labels.token),
                escape_label_value(&labels.source),
                count
            ));
        }

        output.push_str("# HELP oracle_token_sources_available Sources that returned a price for the token in the latest price cycle; at 2 the outlier filter cannot reject anything\n");
        output.push_str("# TYPE oracle_token_sources_available gauge\n");
        for (symbol, count) in self
            .token_sources_available
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            output.push_str(&format!(
                "oracle_token_sources_available{{symbol=\"{}\"}} {}\n",
                escape_label_value(symbol),
                count
            ));
        }

        output.push_str("# HELP oracle_token_price_stale 1 if the token's cached price is older than its stale_after_seconds threshold\n");
        output.push_str("# TYPE oracle_token_price_stale gauge\n");
        for (symbol, stale) in self
            .token_price_stale
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            output.push_str(&format!(
                "oracle_token_price_stale{{symbol=\"{}\"}} {}\n",
                escape_label_value(symbol),
                stale
            ));
        }

        output.push_str("# HELP oracle_submit_failures_total Total number of submit failures\n");
        output.push_str("# TYPE oracle_submit_failures_total counter\n");
        output.push_str(&format!(
            "oracle_submit_failures_total {}\n",
            c.submit_failures
        ));

        output.push_str("# HELP oracle_last_cycle_metrics_update Timestamp of last price/keeper cycle metrics update\n");
        output.push_str("# TYPE oracle_last_cycle_metrics_update gauge\n");
        output.push_str(&format!(
            "oracle_last_cycle_metrics_update {}\n",
            c.last_cycle_metrics_update
        ));

        output.push_str("# HELP oracle_keeper_balance_low_count Total number of cycles with keeper balance below minimum\n");
        output.push_str("# TYPE oracle_keeper_balance_low_count counter\n");
        output.push_str(&format!(
            "oracle_keeper_balance_low_count {}\n",
            c.keeper_balance_low_count
        ));

        output.push_str(
            "# HELP oracle_prices_stale_count Total number of cycles with stale prices\n",
        );
        output.push_str("# TYPE oracle_prices_stale_count counter\n");
        output.push_str(&format!(
            "oracle_prices_stale_count {}\n",
            c.prices_stale_count
        ));

        output.push_str("# HELP oracle_http_requests_total Total HTTP requests by route, method and status class\n");
        output.push_str("# TYPE oracle_http_requests_total counter\n");
        for (labels, count) in &c.http_requests_total {
            output.push_str(&format!(
                "oracle_http_requests_total{{route=\"{}\",method=\"{}\",status_class=\"{}\"}} {}\n",
                escape_label_value(&labels.route),
                escape_label_value(&labels.method),
                escape_label_value(&labels.status_class),
                count
            ));
        }

        // Cumulative histogram. The bucket bounds are the ones
        // `record_http_request` writes into, in ascending order; the last slot
        // is the +Inf catch-all and is always total request count for the
        // route.
        output.push_str(
            "# HELP oracle_http_request_duration_seconds HTTP request duration by route\n",
        );
        output.push_str("# TYPE oracle_http_request_duration_seconds histogram\n");
        for (route, buckets) in &c.http_request_duration_buckets {
            let route_label = escape_label_value(route);
            for (bound, count) in HTTP_DURATION_BUCKETS.iter().zip(buckets) {
                output.push_str(&format!(
                    "oracle_http_request_duration_seconds_bucket{{route=\"{route_label}\",le=\"{bound}\"}} {count}\n"
                ));
            }
        }
        for (route, sum) in &c.http_request_duration_sum {
            output.push_str(&format!(
                "oracle_http_request_duration_seconds_sum{{route=\"{}\"}} {}\n",
                escape_label_value(route),
                sum
            ));
        }
        for (route, buckets) in &c.http_request_duration_buckets {
            output.push_str(&format!(
                "oracle_http_request_duration_seconds_count{{route=\"{}\"}} {}\n",
                escape_label_value(route),
                buckets[HTTP_DURATION_BUCKETS.len() - 1]
            ));
        }

        output
            .push_str("# HELP oracle_http_requests_in_flight HTTP requests currently in flight\n");
        output.push_str("# TYPE oracle_http_requests_in_flight gauge\n");
        output.push_str(&format!(
            "oracle_http_requests_in_flight {}\n",
            c.http_requests_in_flight
        ));

        output.push_str("# HELP oracle_http_auth_failures_total Total number of unauthorized admin access attempts\n");
        output.push_str("# TYPE oracle_http_auth_failures_total counter\n");
        for (route, count) in &c.http_auth_failures_total {
            output.push_str(&format!(
                "oracle_http_auth_failures_total{{route=\"{}\"}} {}\n",
                escape_label_value(route),
                count
            ));
        }

        output
    }
}

pub(crate) fn escape_label_value(value: &str) -> String {
    value
        .replace('\\', r"\\")
        .replace('\n', r"\n")
        .replace('"', r#"\""#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metrics_recording() {
        let metrics = Metrics::new();
        metrics.record_price_cycle(100, 0, 0);
        metrics.record_keeper_cycle(
            200,
            KeeperCycleTally {
                orders: 5,
                deposits: 3,
                withdrawals: 2,
                pending_orders: 6,
                pending_deposits: 3,
                pending_withdrawals: 2,
                errors: 1,
                keeper_balance_low: true,
                prices_stale: false,
            },
        );

        let response = metrics.to_response();
        assert_eq!(response.price_cycle_count, 1);
        assert_eq!(response.price_cycle_latency_ms, 100);
        assert_eq!(response.keeper_cycle_count, 1);
        assert_eq!(response.keeper_cycle_latency_ms, 200);
        assert_eq!(response.orders_executed, 5);
        assert_eq!(response.deposits_executed, 3);
        assert_eq!(response.withdrawals_executed, 2);
        assert_eq!(response.submit_failures, 1);
        assert_eq!(response.keeper_balance_low_count, 1);
        assert_eq!(response.prices_stale_count, 0);
    }

    #[test]
    fn test_prometheus_output() {
        let metrics = Metrics::new();
        metrics.record_price_cycle(100, 3, 1);

        let prometheus = metrics.to_prometheus("testnet");
        assert!(prometheus.contains("oracle_price_cycles_total 1"));
        assert!(prometheus.contains("oracle_price_cycle_duration_seconds 0.1"));
    }

    // A gated or failed cycle with pending work must be alertable even though
    // it executed nothing — "no work" and "all work failed" are different.
    #[test]
    fn keeper_cycle_all_failed_counts_only_cycles_with_pending_work() {
        let metrics = Metrics::new();
        let gated = KeeperCycleTally {
            orders: 0,
            deposits: 0,
            withdrawals: 0,
            pending_orders: 2,
            pending_deposits: 1,
            pending_withdrawals: 0,
            errors: 0,
            keeper_balance_low: true,
            prices_stale: false,
        };
        assert!(gated.all_failed());
        metrics.record_keeper_cycle(10, gated);

        let idle = KeeperCycleTally {
            pending_orders: 0,
            pending_deposits: 0,
            pending_withdrawals: 0,
            ..KeeperCycleTally::default()
        };
        assert!(!idle.all_failed());
        metrics.record_keeper_cycle(10, idle);

        let partial = KeeperCycleTally {
            orders: 1,
            pending_orders: 3,
            ..KeeperCycleTally::default()
        };
        assert!(!partial.all_failed());
        metrics.record_keeper_cycle(10, partial);

        let output = metrics.to_prometheus();
        assert!(
            output.contains("oracle_keeper_cycle_all_failed_total 1"),
            "{output}"
        );
        // The gauge reports the *latest* cycle (the partial one, with 3
        // pending orders), not a cumulative total.
        assert!(
            output.contains("oracle_keeper_cycle_pending_keys{kind=\"orders\"} 3"),
            "{output}"
        );
        assert!(
            output.contains("oracle_keeper_cycle_pending_keys{kind=\"deposits\"} 0"),
            "{output}"
        );
    }

    #[test]
    fn keeper_cycle_pending_counts_are_emitted_per_kind() {
        let metrics = Metrics::new();
        metrics.record_keeper_cycle(
            10,
            KeeperCycleTally {
                orders: 1,
                pending_orders: 4,
                pending_deposits: 2,
                pending_withdrawals: 7,
                ..KeeperCycleTally::default()
            },
        );

        let output = metrics.to_prometheus();
        assert!(output.contains("# TYPE oracle_keeper_cycle_pending_keys gauge"));
        assert!(output.contains("oracle_keeper_cycle_pending_keys{kind=\"orders\"} 4"));
        assert!(output.contains("oracle_keeper_cycle_pending_keys{kind=\"deposits\"} 2"));
        assert!(output.contains("oracle_keeper_cycle_pending_keys{kind=\"withdrawals\"} 7"));
    }

    #[test]
    fn token_fetch_failures_accumulates_across_price_cycles() {
        let metrics = Metrics::new();
        metrics.record_price_cycle(50, 2, 1);
        metrics.record_price_cycle(60, 3, 2);

        let resp = metrics.to_response();
        assert_eq!(resp.token_fetch_failures, 3, "1 + 2 = 3 total failures");
    }

    #[test]
    fn token_fetch_ok_accumulates_across_price_cycles() {
        let metrics = Metrics::new();
        metrics.record_price_cycle(50, 4, 0);
        metrics.record_price_cycle(60, 2, 1);

        let resp = metrics.to_response();
        assert_eq!(resp.token_fetch_ok, 6, "4 + 2 = 6 total successes");
    }

    #[test]
    fn prometheus_exposes_build_identity() {
        let metrics = Metrics::new();
        let output = metrics.to_prometheus("testnet");

        assert!(output.contains("# TYPE oracle_build_info gauge"));
        assert!(output.contains(&format!(
            "oracle_build_info{{version=\"{BUILD_VERSION}\",commit=\"{BUILD_COMMIT}\",rustc=\"{BUILD_RUSTC}\",network=\"testnet\"}} 1"
        )));
    }

    #[test]
    fn token_source_failures_are_exported_with_bounded_labels() {
        let metrics = Metrics::new();
        metrics.record_token_source_fetch_failure("XLM", "CXLM", "pyth");
        metrics.record_token_source_fetch_failure("XLM", "CXLM", "pyth");
        metrics.record_token_source_fetch_failure("BTC", "CBTC", "binance");

        let prometheus = metrics.to_prometheus("testnet");
        assert!(prometheus.contains(
            "oracle_token_source_fetch_failures_total{symbol=\"XLM\",token=\"CXLM\",source=\"pyth\"} 2"
        ));
        assert!(prometheus.contains(
            "oracle_token_source_fetch_failures_total{symbol=\"BTC\",token=\"CBTC\",source=\"binance\"} 1"
        ));
    }

    #[test]
    fn prometheus_label_values_are_escaped() {
        let metrics = Metrics::new();
        metrics.record_token_source_fetch_failure("A\"B", "C\\D", "line\nfeed");

        let prometheus = metrics.to_prometheus("testnet");
        assert!(prometheus.contains(
            "oracle_token_source_fetch_failures_total{symbol=\"A\\\"B\",token=\"C\\\\D\",source=\"line\\nfeed\"} 1"
        ));
    }

    /// The exposed timestamp is cycle-scoped (it matches the
    /// `oracle_last_cycle_metrics_update` gauge), so HTTP instrumentation must
    /// not make it look like a price/keeper cycle ran.
    #[test]
    fn http_metrics_do_not_advance_last_cycle_metrics_update() {
        let metrics = Metrics::new();

        metrics.record_http_request("/oracle/status", "GET", 200, 5);
        metrics.record_http_auth_failure("/admin/status");
        assert_eq!(metrics.to_response().last_cycle_metrics_update, 0);

        metrics.record_price_cycle(10, 1, 0);
        assert!(metrics.to_response().last_cycle_metrics_update > 0);
    }

    #[test]
    fn test_http_request_metrics_bounded_cardinality() {
        let metrics = Metrics::new();
        // Even if we record multiple unknown paths, they should only use the route provided.
        // In our axum layer we use MatchedPath, or "/unmatched" fallback.
        metrics.record_http_request("/unmatched", "GET", 404, 15);
        metrics.record_http_request("/unmatched", "GET", 404, 25);

        let output = metrics.to_prometheus("testnet");
        let matches = output.matches("oracle_http_requests_total").count();
        // 2 matches: one for the HELP/TYPE header, one for the actual metric.
        assert_eq!(matches, 3);
        assert!(output.contains("oracle_http_requests_total{route=\"/unmatched\",method=\"GET\",status_class=\"4xx\"} 2"));
    }

    // #1467 — the latest per-symbol source count is exported as a gauge.
    #[test]
    fn token_sources_available_reports_the_latest_count() {
        let metrics = Metrics::new();
        metrics.set_token_sources_available("TBTC", 3);
        metrics.set_token_sources_available("TBTC", 2);

        let output = metrics.to_prometheus("testnet");
        assert!(output.contains("# TYPE oracle_token_sources_available gauge"));
        assert!(output.contains("oracle_token_sources_available{symbol=\"TBTC\"} 2"));
        assert!(!output.contains("oracle_token_sources_available{symbol=\"TBTC\"} 3"));
    }

    #[test]
    fn duplicate_metric_names_are_emitted_once_with_accumulated_value() {
        let metrics = Metrics::new();
        metrics.record_price_cycle(10, 1, 0);
        metrics.record_price_cycle(20, 1, 0);
        metrics.record_token_source_fetch_failure("XLM", "CXLM", "pyth");
        metrics.record_token_source_fetch_failure("XLM", "CXLM", "pyth");

        let output = metrics.to_prometheus("testnet");
        assert_eq!(output.matches("# HELP oracle_price_cycles_total").count(), 1);
        assert_eq!(output.matches("# TYPE oracle_price_cycles_total").count(), 1);
        assert_eq!(
            output
                .matches("# HELP oracle_token_source_fetch_failures_total")
                .count(),
            1
        );
        assert_eq!(
            output
                .matches("# TYPE oracle_token_source_fetch_failures_total")
                .count(),
            1
        );
        assert!(output.contains("oracle_price_cycles_total 2"), "{output}");
        assert!(
            output.contains(
                "oracle_token_source_fetch_failures_total{symbol=\"XLM\",token=\"CXLM\",source=\"pyth\"} 2"
            ),
            "{output}"
        );
    /// #1581 — an observation exactly on a price-cycle bucket bound is
    /// counted in that bucket (`le` is inclusive).
    #[test]
    fn price_cycle_histogram_includes_exact_bucket_boundary() {
        let m = Metrics::new();
        // Exactly 0.25 s.
        m.record_price_cycle(250, 1, 0);

        let prom = m.to_prometheus("testnet");
        assert!(
            prom.contains("oracle_price_cycle_duration_seconds_histogram_bucket{le=\"0.25\"} 1"),
            "le=0.25 must include an exact 0.25 s observation:\n{prom}"
        );
        assert!(
            prom.contains("oracle_price_cycle_duration_seconds_histogram_bucket{le=\"0.5\"} 1"),
            "cumulative 0.5 bucket must also count it:\n{prom}"
        );
    }

    /// #1582 — an observation exactly on a keeper-cycle bucket bound is
    /// counted in that bucket (`le` is inclusive).
    #[test]
    fn keeper_cycle_histogram_includes_exact_bucket_boundary() {
        let m = Metrics::new();
        // Exactly 2.5 s.
        m.record_keeper_cycle(2_500, KeeperCycleTally::default());

        let prom = m.to_prometheus("testnet");
        assert!(
            prom.contains("oracle_keeper_cycle_duration_seconds_histogram_bucket{le=\"2.5\"} 1"),
            "le=2.5 must include an exact 2.5 s observation:\n{prom}"
        );
        assert!(
            prom.contains("oracle_keeper_cycle_duration_seconds_histogram_bucket{le=\"5\"} 1"),
            "cumulative 5 bucket must also count it:\n{prom}"
        );
    // #1615 — token-level staleness is exported as a 0/1 gauge.
    #[test]
    fn token_price_stale_reports_latest_flag() {
        let metrics = Metrics::new();
        metrics.set_token_price_stale("TBTC", true);
        metrics.set_token_price_stale("TETH", false);

        let output = metrics.to_prometheus("testnet");
        assert!(output.contains("# TYPE oracle_token_price_stale gauge"));
        assert!(output.contains("oracle_token_price_stale{symbol=\"TBTC\"} 1"));
        assert!(output.contains("oracle_token_price_stale{symbol=\"TETH\"} 0"));

        metrics.set_token_price_stale("TBTC", false);
        let output = metrics.to_prometheus("testnet");
        assert!(output.contains("oracle_token_price_stale{symbol=\"TBTC\"} 0"));
    }
}
    // #1562 - counters near u64::MAX must saturate, not panic or wrap.
    #[test]
    fn counters_saturate_near_u64_max() {
        let metrics = Metrics::new();
        metrics.seed_token_fetch_ok_for_tests(u64::MAX - 1);
        metrics.record_price_cycle(1, 5, 0);
        assert_eq!(metrics.to_response().token_fetch_ok, u64::MAX);

        metrics.seed_token_fetch_ok_for_tests(u64::MAX);
        metrics.record_price_cycle(1, 1, 0);
        assert_eq!(metrics.to_response().token_fetch_ok, u64::MAX);
    }

#[cfg(test)]
mod escape_label_value_tests {
    use super::*;

    // #1409 — exact output locks the escape ORDER (backslash first) and
    // documents that \r is left untouched.
    #[test]
    fn test_escape_label_value_escapes_backslash_newline_and_quote() {
        let cases = [
            (r"a\b", r"a\\b"),
            ("a\"b", "a\\\"b"),
            ("a\nb", "a\\nb"),
            ("a\r\nb", "a\r\\nb"),
            ("a\\b\"c\nd", "a\\\\b\\\"c\\nd"),
        ];
        for (input, expected) in cases {
            assert_eq!(escape_label_value(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn http_duration_buckets_capture_sub_millisecond_latency() {
        let metrics = Metrics::new();
        metrics.record_http_request_duration(
            "/prices",
            "GET",
            200,
            std::time::Duration::from_micros(250),
        );
        metrics.record_http_request_duration(
            "/prices",
            "GET",
            200,
            std::time::Duration::from_millis(2),
        );

        let prom = metrics.to_prometheus("testnet");
        assert!(prom.contains("oracle_http_request_duration_seconds_bucket{route=\"/prices\",le=\"0.0005\"} 1"));
        assert!(prom.contains("oracle_http_request_duration_seconds_bucket{route=\"/prices\",le=\"0.01\"} 2"));
    }
}
