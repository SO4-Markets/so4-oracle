use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use shared_config::{ConfigError, TokenConfig};

use crate::binance::BINANCE_TICKER_PRICE_URL;
use crate::coinbase::COINBASE_EXCHANGE_RATES_URL;
use crate::keeper::DEFAULT_MIN_KEEPER_BALANCE_XLM;
use crate::network_config::{MAINNET_PASSPHRASE, TESTNET_PASSPHRASE, TESTNET_RPC_URL};
use crate::pyth::PYTH_HERMES_URL;

pub const ENV_KEY: &str = "PRICE_FEED_CONFIG";
pub const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8080";
pub const DEFAULT_TESTNET_HORIZON_URL: &str = "https://horizon-testnet.stellar.org";
pub const DEFAULT_MAINNET_HORIZON_URL: &str = "https://horizon.stellar.org";
/// Default `PRICE_LOOP_MS`: one fetch/aggregate/submit cycle per second.
///
/// API tier requirement: every cycle hits each configured source for every
/// token. Binance and Pyth batch per cycle (one HTTP request each); Coinbase
/// is one request per token. The stock `config/tokens.json` (three market
/// sources + one `fixed`) therefore issues about five public-endpoint
/// requests per second, which fits the free/public tiers of Binance,
/// Coinbase, and Pyth Hermes. Raising token count or lowering
/// `PRICE_LOOP_MS` toward `MIN_LOOP_MS` (250) multiplies that rate and will
/// start returning 429s on free tiers — source clients treat 429 as
/// retryable, but sustained throttling lets prices go stale. A paid API tier
/// is required before raising the token set or shrinking the interval.
pub const DEFAULT_PRICE_LOOP_MS: u64 = 1_000;
pub const DEFAULT_KEEPER_LOOP_MS: u64 = 1_500;
/// Longest accepted `stale_after_seconds`. The oracle contract rejects a
/// `SignedPrice` whose timestamp is more than 300 s old, so a longer window
/// could never be submitted; keep a 30 s margin for signing/submission latency
/// (#1292).
pub const MAX_STALE_AFTER_SECONDS: u64 = 270;
/// Default inclusion fee (stroops) for `set_prices` transactions.
pub const DEFAULT_SET_PRICES_TX_FEE: u32 = 1_000_000;
/// Default inclusion fee (stroops) for keeper handler transactions.
pub const DEFAULT_KEEPER_TX_FEE: u32 = 2_000_000;
/// Highest inclusion fee accepted for `SET_PRICES_TX_FEE` or `KEEPER_TX_FEE`:
/// 1 XLM per transaction (#1463). The vars are `u32` stroops, so without a
/// bound a mistyped extra three zeros is a 1000x fee accepted at boot and paid
/// on every submission at keeper-loop cadence.
pub const MAX_TX_FEE_STROOPS: u32 = 10_000_000;
/// A fee above this multiple of its default is accepted but logged at
/// startup, so a deliberate raise is visible in the boot logs (#1463).
const TX_FEE_WARN_MULTIPLIER: u32 = 2;
/// Default timeout in seconds for graceful shutdown of background tasks.
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECS: u64 = 30;
/// Lower bound for `PRICE_LOOP_MS` / `KEEPER_LOOP_MS` (#1464). Below it the
/// price loop floods Binance/Coinbase/Pyth and the keeper loop floods the
/// Stellar RPC, and `/ready`'s `3 × interval` staleness threshold shrinks to
/// a few milliseconds.
pub const MIN_LOOP_MS: u64 = 250;
/// Upper bound for `PRICE_LOOP_MS` / `KEEPER_LOOP_MS` (#1464).
pub const MAX_LOOP_MS: u64 = 60_000;
/// Sanity cap for `KEEPER_INDEX` (#1465). The contract has no fixed slot
/// count — the index selects the `data_store` slot holding this keeper's
/// public key — so this only catches typos; keepers are numbered from 0.
pub const MAX_KEEPER_INDEX: u32 = 255;
/// Shortest `PYTH_API_KEY` accepted (#1466), so a truncated paste fails at
/// boot instead of on every price cycle.
pub const MIN_PYTH_API_KEY_LEN: usize = 16;

/// Default retry attempts for a single price-source fetch (#1614).
pub const DEFAULT_SOURCE_RETRY_ATTEMPTS: u32 = 3;
/// Default base backoff delay (ms) before the first price-source retry (#1614).
pub const DEFAULT_SOURCE_RETRY_BASE_DELAY_MS: u64 = 100;
/// Env var holding an optional JSON map of per-source retry overrides (#1614).
pub const SOURCE_RETRY_CONFIG_KEY: &str = "SOURCE_RETRY_CONFIG";

/// Retry/backoff parameters for one price source (#1614).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceRetryPolicy {
    /// Maximum fetch attempts including the first call. Range 1 to 10.
    pub attempts: u32,
    /// Base backoff delay in milliseconds before the first retry. Range 1 to
    /// 60_000; the delay doubles each retry up to `MAX_BACKOFF_DELAY_MS`.
    pub base_delay_ms: u64,
}

impl Default for SourceRetryPolicy {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_SOURCE_RETRY_ATTEMPTS,
            base_delay_ms: DEFAULT_SOURCE_RETRY_BASE_DELAY_MS,
        }
    }
}

/// Oracle-specific view of a token feed config.
/// Re-exports fields from `TokenConfig` for backward compatibility with
/// the rest of the oracle crate.
pub type TokenFeedConfig = TokenConfig;

#[derive(Debug, Clone)]
pub struct PriceFeedConfig {
    pub tokens: Vec<TokenFeedConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Network {
    Testnet,
    Mainnet,
}

impl Network {
    pub const ALL: [Network; 2] = [Network::Testnet, Network::Mainnet];

    pub fn as_str(&self) -> &'static str {
        match self {
            Network::Testnet => "testnet",
            Network::Mainnet => "mainnet",
        }
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Network {
    type Err = EnvError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Network::ALL
            .iter()
            .find(|network| network.as_str() == s)
            .cloned()
            .ok_or_else(|| EnvError::InvalidVar {
                var: "STELLAR_NETWORK",
                reason: format!(
                    "unknown network '{s}'; expected {}",
                    Network::ALL
                        .iter()
                        .map(|network| format!("'{network}'"))
                        .collect::<Vec<_>>()
                        .join(" or ")
                ),
            })
    }
}

/// Guarded secret wrapper wiped on drop (#1226, #1530).
///
/// Redaction & serialization guards:
/// - `fmt::Debug` and `fmt::Display` always emit `"<redacted>"` so tracing
///   fields, error chains, and panic messages can never disclose raw secret bytes.
/// - `serde::Serialize` serializes `"<redacted>"` instead of the underlying token.
/// - `PartialEq` compares bytes in constant time (`crate::auth::constant_time_eq`).
#[derive(Clone)]
pub struct SecretString(zeroize::Zeroizing<String>);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(zeroize::Zeroizing::new(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Redacts secret contents from debug formatting (`{:?}`) to prevent log leakage.
impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Redacts secret contents from display formatting (`{}`) to prevent log leakage.
impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Constant-time equality guard to avoid timing side channels during comparison.
impl PartialEq for SecretString {
    fn eq(&self, other: &Self) -> bool {
        crate::auth::constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

/// Serialization guard ensuring `SecretString` never leaks plaintext in JSON or structured telemetry.
impl serde::Serialize for SecretString {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("<redacted>")
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Address and port the HTTP server binds to. Env: `BIND_ADDR`, default `0.0.0.0:8080`.
    pub bind_addr: SocketAddr,
    /// Stellar network to connect to. Env: `STELLAR_NETWORK`, default `testnet`.
    pub network: Network,
    /// Stellar network passphrase for transaction signing.
    pub network_passphrase: String,
    /// Stellar RPC node URL. Env: `STELLAR_RPC_URL` (defaults to public testnet RPC).
    pub stellar_rpc_url: String,
    /// Horizon server URL for account queries. Env: `HORIZON_URL`.
    pub horizon_url: String,
    /// On-chain oracle contract address. Env: `ORACLE_CONTRACT_ID`.
    pub oracle_contract_id: String,
    /// On-chain role-store contract address. Env: `ROLE_STORE`.
    pub role_store_contract_id: String,
    /// On-chain data-store contract address. Env: `DATA_STORE`.
    pub data_store_contract_id: String,
    /// On-chain order-handler contract address. Env: `ORDER_HANDLER`.
    pub order_handler_contract_id: String,
    /// On-chain deposit-handler contract address. Env: `DEPOSIT_HANDLER`.
    pub deposit_handler_contract_id: String,
    /// On-chain withdrawal-handler contract address. Env: `WITHDRAWAL_HANDLER`.
    pub withdrawal_handler_contract_id: String,
    /// On-chain reader contract address. Env: `READER`.
    pub reader_contract_id: String,
    /// `KEEPER_PRIVATE_KEY` (hex-encoded 32-byte ed25519 seed) decoded once at
    /// config load (#1472, #1473). `None` when unset; an undecodable value is
    /// a boot failure naming the underlying error. The raw string is dropped
    /// inside `from_lookup`, so the decoded key is the only copy in memory.
    pub keeper_private_key: Option<std::sync::Arc<ed25519_dalek::SigningKey>>,
    /// `KEEPER_SECRET_KEY` (S-prefixed strkey) decoded once at config load
    /// (#1472, #1473). `None` when unset; an undecodable value is a boot
    /// failure naming the underlying error.
    pub keeper_secret_key: Option<std::sync::Arc<ed25519_dalek::SigningKey>>,
    /// Keeper Stellar account ID (G-prefixed strkey). Env: `KEEPER_ACCOUNT_ID`.
    pub keeper_account_id: String,
    /// Index of this keeper instance. It is written into every signed price
    /// and selects the `data_store` slot whose public key the oracle contract
    /// verifies the signature against, so it must match the slot this
    /// keeper's key was registered in. Has no work-partitioning behavior —
    /// every instance processes the full pending-work set regardless of index.
    /// Env: `KEEPER_INDEX`, default `0`, at most [`MAX_KEEPER_INDEX`].
    pub keeper_index: u32,
    /// Optional bearer token for admin API endpoints. Env: `ADMIN_API_TOKEN`.
    pub admin_api_token: Option<SecretString>,
    /// API key used to authenticate requests to the production Hermes endpoint.
    pub pyth_api_key: Option<SecretString>,
    /// Coinbase exchange-rates base URL. Env: `COINBASE_BASE_URL`.
    /// Overridable in tests to point at a mock server instead of production.
    pub coinbase_base_url: String,
    /// Binance ticker-price base URL. Env: `BINANCE_BASE_URL`.
    /// Overridable in tests to point at a mock server instead of production.
    pub binance_base_url: String,
    /// Pyth Hermes base URL. Env: `PYTH_HERMES_URL`.
    /// Overridable in tests to point at a mock server instead of production.
    pub pyth_hermes_url: String,
    /// Minimum keeper XLM balance before halting (in XLM, not stroops). Env: `MIN_KEEPER_BALANCE_XLM`.
    pub min_keeper_balance_xlm: f64,
    /// Inclusion fee (stroops) for oracle `set_prices` transactions.
    pub set_prices_tx_fee: u32,
    /// Inclusion fee (stroops) for keeper handler execute/freeze transactions.
    pub keeper_tx_fee: u32,
    /// Interval between price-feed refresh cycles. Env: `PRICE_LOOP_MS`, default 1000ms.
    pub price_loop_interval: Duration,
    /// Interval between keeper execution cycles. Env: `KEEPER_LOOP_MS`, default 1500ms.
    /// Valid range: `MIN_LOOP_MS`–`MAX_LOOP_MS` (250–60000 ms).
    pub keeper_loop_interval: Duration,
    /// Token feed configuration (symbols, sources, addresses).
    pub price_feed: PriceFeedConfig,
    /// Per-price-source retry overrides (#1614). Sources absent from the map
    /// use [`SourceRetryPolicy::default`]. Parsed from `SOURCE_RETRY_CONFIG`.
    pub source_retry_policies: std::collections::BTreeMap<String, SourceRetryPolicy>,
    /// Maximum entries retained in the in-memory failure ring buffer (#1537).
    /// Env: `FAILURE_RING_CAPACITY`, default `256`, max `10_000`.
    pub failure_ring_capacity: usize,
    /// Base URL for Coinbase exchange-rate requests. Defaults to the production
    /// endpoint; `COINBASE_BASE_URL` overrides it. Test-only override for
    /// pointing price fetches at a local mock server (#1264).
    pub coinbase_base_url: String,
    /// Base URL for Binance spot-price requests. Defaults to the production
    /// endpoint; `BINANCE_BASE_URL` overrides it. Test-only override for
    /// pointing price fetches at a local mock server (#1264).
    pub binance_base_url: String,
}

/// Minimum length of `ADMIN_API_TOKEN`; shorter tokens are brute-forceable (#1214).
pub const MIN_ADMIN_API_TOKEN_LEN: usize = 32;
/// The sample value shipped in `.env.example`, rejected so it can't reach production.
pub const ADMIN_API_TOKEN_PLACEHOLDER: &str = "your-admin-api-token-here";

/// Reject admin tokens that are too short or still the documented placeholder (#1214).
/// Never includes the token itself in the error.
fn validate_admin_api_token(token: &str) -> Result<(), String> {
    if token.trim() == ADMIN_API_TOKEN_PLACEHOLDER {
        return Err("is still the .env.example placeholder; generate a random token".to_string());
    }
    if token.trim().chars().count() < MIN_ADMIN_API_TOKEN_LEN {
        return Err(format!(
            "must be at least {MIN_ADMIN_API_TOKEN_LEN} characters (e.g. `openssl rand -hex 32`)"
        ));
    }
    Ok(())
}

/// Reject a Pyth key that is visibly malformed (#1466): whitespace inside it
/// or too short to be a whole key. Never includes the key in the error.
fn validate_pyth_api_key(key: &str) -> Result<(), String> {
    if key.chars().any(char::is_whitespace) {
        return Err("must not contain whitespace (check for a stray space or newline)".to_string());
    }
    if key.chars().count() < MIN_PYTH_API_KEY_LEN {
        return Err(format!(
            "must be at least {MIN_PYTH_API_KEY_LEN} characters (truncated?)"
        ));
    }
    Ok(())
}

/// Reject a `KEEPER_INDEX` above [`MAX_KEEPER_INDEX`] at boot (#1465), rather
/// than per batch when the contract finds no key in that `data_store` slot.
fn validate_keeper_index(index: u32) -> Result<u32, EnvError> {
    if index > MAX_KEEPER_INDEX {
        return Err(EnvError::InvalidVar {
            var: "KEEPER_INDEX",
            reason: format!(
                "must be between 0 and {MAX_KEEPER_INDEX} (the data_store slot this keeper's \
                 public key is registered in), got {index}"
            ),
        });
    }
    Ok(index)
}

/// Bound a loop interval to `MIN_LOOP_MS..=MAX_LOOP_MS` (#1464).
fn validate_loop_ms(var: &'static str, ms: u64) -> Result<Duration, EnvError> {
    if !(MIN_LOOP_MS..=MAX_LOOP_MS).contains(&ms) {
        return Err(EnvError::InvalidVar {
            var,
            reason: format!("must be between {MIN_LOOP_MS} and {MAX_LOOP_MS} ms, got {ms}"),
        });
    }
    Ok(Duration::from_millis(ms))
}

/// Symbols of tokens that list the `pyth` source while no `PYTH_API_KEY` is
/// set (#1466) — every pyth fetch for them fails.
fn pyth_symbols_without_key(price_feed: &PriceFeedConfig, has_key: bool) -> Vec<&str> {
    if has_key {
        return Vec::new();
    }
    price_feed
        .tokens
        .iter()
        .filter(|token| token.sources.iter().any(|source| source == "pyth"))
        .map(|token| token.symbol.as_str())
        .collect()
}

/// True when one source outage can leave the token aggregating exactly two
/// prices (#1467): three or more sources but `min_sources < 3`. At two prices
/// the MAD-based outlier filter cannot reject anything.
pub fn outlier_rejection_can_degrade(token: &TokenFeedConfig) -> bool {
    token.sources.len() >= 3 && token.min_sources < 3
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvError {
    MissingVar(&'static str),
    InvalidVar { var: &'static str, reason: String },
    TokenConfig(ConfigError),
}

impl fmt::Display for EnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvError::MissingVar(var) => write!(f, "required env var '{var}' is not set"),
            EnvError::InvalidVar { var, reason } => write!(f, "invalid env var '{var}': {reason}"),
            EnvError::TokenConfig(error) => write!(f, "invalid PRICE_FEED_CONFIG: {error}"),
        }
    }
}

impl std::error::Error for EnvError {}

impl From<ConfigError> for EnvError {
    fn from(value: ConfigError) -> Self {
        EnvError::TokenConfig(value)
    }
}

/// A collection of one or more environment-variable configuration errors.
///
/// Returned by [`Config::from_env`] when multiple fields are invalid or
/// missing, allowing the caller to report every problem in a single pass
/// rather than failing on the first one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvErrors(pub Vec<EnvError>);

impl EnvErrors {
    /// Human-readable exit summary enumerating every configuration error and exit code (#1544).
    pub fn exit_summary(&self, exit_code: i32) -> String {
        let mut lines = Vec::with_capacity(self.0.len() + 1);
        lines.push(format!(
            "startup aborted (exit code {exit_code}): {} configuration problem(s) detected:",
            self.0.len()
        ));
        for (idx, err) in self.0.iter().enumerate() {
            lines.push(format!("  {}. {err}", idx + 1));
        }
        lines.join("\n")
    }
}

impl fmt::Display for EnvErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, err) in self.0.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            write!(f, "{err}")?;
        }
        Ok(())
    }
}

impl std::error::Error for EnvErrors {}

impl Config {
    pub fn from_env() -> Result<Self, EnvErrors> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Result<Self, EnvErrors> {
        let mut errors: Vec<EnvError> = Vec::new();

        macro_rules! collect_or_default {
            ($expr:expr, $default:expr) => {
                match $expr {
                    Ok(val) => val,
                    Err(e) => {
                        errors.push(e.into());
                        $default
                    }
                }
            };
        }

        let network_raw = lookup("STELLAR_NETWORK").unwrap_or_else(|| "testnet".to_string());
        let network = network_raw.parse().unwrap_or_else(|error| {
            errors.push(error);
            Network::Testnet
        });

        let bind_addr = collect_or_default!(
            parse_or_default(&mut lookup, "BIND_ADDR", DEFAULT_BIND_ADDR),
            DEFAULT_BIND_ADDR.parse().unwrap()
        );
        let (network_passphrase, stellar_rpc_url, horizon_url) = match network {
            Network::Testnet => (
                TESTNET_PASSPHRASE.to_string(),
                lookup("STELLAR_RPC_URL").unwrap_or_else(|| TESTNET_RPC_URL.to_string()),
                lookup("HORIZON_URL").unwrap_or_else(|| DEFAULT_TESTNET_HORIZON_URL.to_string()),
            ),
            Network::Mainnet => (
                MAINNET_PASSPHRASE.to_string(),
                collect_or_default!(required(&mut lookup, "STELLAR_RPC_URL"), String::new()),
                lookup("HORIZON_URL").unwrap_or_else(|| DEFAULT_MAINNET_HORIZON_URL.to_string()),
            ),
        };

        let oracle_contract_id = match network {
            Network::Mainnet => {
                collect_or_default!(required(&mut lookup, "ORACLE_CONTRACT_ID"), String::new())
            }
            Network::Testnet => collect_or_default!(
                required_any(&mut lookup, "ORACLE_CONTRACT_ID", "ORACLE"),
                String::new()
            ),
        };

        let price_feed = collect_or_default!(
            load_price_feed_config(lookup(ENV_KEY).as_deref()).map_err(EnvError::from),
            PriceFeedConfig { tokens: vec![] }
        );

        let source_retry_policies = collect_or_default!(
            load_source_retry_policies(lookup("SOURCE_RETRY_CONFIG").as_deref()),
            Default::default()
        );

        let failure_ring_capacity: usize = collect_or_default!(
            (|| {
                let cap: usize = parse_or_default(
                    &mut lookup,
                    "FAILURE_RING_CAPACITY",
                    &crate::state::FAILURE_RING_CAPACITY.to_string(),
                )?;
                if cap == 0 || cap > crate::state::MAX_FAILURE_RING_CAPACITY {
                    return Err(EnvError::InvalidVar {
                        var: "FAILURE_RING_CAPACITY",
                        reason: format!(
                            "must be between 1 and {}, got {cap}",
                            crate::state::MAX_FAILURE_RING_CAPACITY
                        ),
                    });
                }
                Ok(cap)
            })(),
            crate::state::FAILURE_RING_CAPACITY
        );

        let role_store_contract_id =
            collect_or_default!(required(&mut lookup, "ROLE_STORE"), String::new());
        let data_store_contract_id =
            collect_or_default!(required(&mut lookup, "DATA_STORE"), String::new());
        let order_handler_contract_id =
            collect_or_default!(required(&mut lookup, "ORDER_HANDLER"), String::new());
        let deposit_handler_contract_id =
            collect_or_default!(required(&mut lookup, "DEPOSIT_HANDLER"), String::new());
        let withdrawal_handler_contract_id =
            collect_or_default!(required(&mut lookup, "WITHDRAWAL_HANDLER"), String::new());
        let reader_contract_id =
            collect_or_default!(required(&mut lookup, "READER"), String::new());

        // Decode the keys at load rather than only shape-checking them (#1473, #1533).
        // Raw strings and intermediate decoded byte buffers are zeroized immediately
        // after `SigningKey` construction so no plaintext key material lingers.
        use zeroize::Zeroize;
        let mut keeper_private_key_raw =
            collect_or_default!(required(&mut lookup, "KEEPER_PRIVATE_KEY"), String::new());
        let keeper_private_key = if !keeper_private_key_raw.is_empty() {
            collect_or_default!(
                (|| {
                    let mut value = validate_hex_key(
                        "KEEPER_PRIVATE_KEY",
                        std::mem::take(&mut keeper_private_key_raw),
                        32,
                    )?;
                    let decoded = crate::signing::signing_key_from_hex(&value)
                        .map(|key| Some(std::sync::Arc::new(key)))
                        .map_err(|err| EnvError::InvalidVar {
                            var: "KEEPER_PRIVATE_KEY",
                            reason: err.to_string(),
                        });
                    value.zeroize();
                    decoded
                })(),
                None
            )
        } else {
            None
        };
        keeper_private_key_raw.zeroize();

        let mut keeper_secret_key_raw =
            collect_or_default!(required(&mut lookup, "KEEPER_SECRET_KEY"), String::new());
        let keeper_secret_key = if !keeper_secret_key_raw.is_empty() {
            collect_or_default!(
                (|| {
                    let mut value = validate_strkey(
                        "KEEPER_SECRET_KEY",
                        std::mem::take(&mut keeper_secret_key_raw),
                        'S',
                    )?;
                    let decoded = crate::chain::tx_builder::signing_key_from_secret(&value)
                        .map(|key| Some(std::sync::Arc::new(key)))
                        .map_err(|err| EnvError::InvalidVar {
                            var: "KEEPER_SECRET_KEY",
                            reason: err.to_string(),
                        });
                    value.zeroize();
                    decoded
                })(),
                None
            )
        } else {
            None
        };
        keeper_secret_key_raw.zeroize();

        let keeper_account_id_raw =
            collect_or_default!(required(&mut lookup, "KEEPER_ACCOUNT_ID"), String::new());
        let keeper_account_id = if !keeper_account_id_raw.is_empty() {
            collect_or_default!(
                validate_strkey("KEEPER_ACCOUNT_ID", keeper_account_id_raw, 'G'),
                String::new()
            )
        } else {
            String::new()
        };

        let keeper_index = collect_or_default!(
            parse_or_default(&mut lookup, "KEEPER_INDEX", "0").and_then(validate_keeper_index),
            0u32
        );

        let admin_api_token = lookup("ADMIN_API_TOKEN")
            .filter(|value| !value.trim().is_empty())
            .and_then(|value| match validate_admin_api_token(&value) {
                Ok(()) => Some(SecretString::new(value)),
                Err(reason) => {
                    errors.push(EnvError::InvalidVar {
                        var: "ADMIN_API_TOKEN",
                        reason,
                    });
                    None
                }
            });
        let pyth_api_key = lookup("PYTH_API_KEY")
            .filter(|value| !value.trim().is_empty())
            .and_then(|value| match validate_pyth_api_key(&value) {
                Ok(()) => Some(SecretString::new(value)),
                Err(reason) => {
                    errors.push(EnvError::InvalidVar {
                        var: "PYTH_API_KEY",
                        reason,
                    });
                    None
                }
            });

        // Price-source endpoints are configurable so integration tests can run
        // a real AppState against a local mock server. The fetch functions take
        // the base URL from their caller; nothing reaches a hard-coded
        // production host via the price loop (#1264).
        let mut url_or_default = |var: &'static str, default: &str| {
            lookup(var)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        let coinbase_base_url = url_or_default("COINBASE_BASE_URL", COINBASE_EXCHANGE_RATES_URL);
        let binance_base_url = url_or_default("BINANCE_BASE_URL", BINANCE_TICKER_PRICE_URL);
        let pyth_hermes_url = url_or_default("PYTH_HERMES_URL", PYTH_HERMES_URL);

        let min_keeper_balance_xlm: f64 = collect_or_default!(
            (|| {
                let value: f64 = parse_or_default(
                    &mut lookup,
                    "MIN_KEEPER_BALANCE_XLM",
                    &DEFAULT_MIN_KEEPER_BALANCE_XLM.to_string(),
                )?;
                if !value.is_finite() || value < 0.0 {
                    return Err(EnvError::InvalidVar {
                        var: "MIN_KEEPER_BALANCE_XLM",
                        reason: format!("must be a finite, non-negative number, got {value}"),
                    });
                }
                Ok(value)
            })(),
            DEFAULT_MIN_KEEPER_BALANCE_XLM
        );
        if balance_gate_disabled(min_keeper_balance_xlm) {
            tracing::warn!(
                min_keeper_balance_xlm,
                "MIN_KEEPER_BALANCE_XLM=0 disables the keeper balance gate: no low-balance \
                 error, /ready gate or metric will fire before submissions fail for \
                 insufficient funds — use only for local testing"
            );
        }

        let set_prices_tx_fee: u32 = collect_or_default!(
            (|| {
                let fee: u32 = parse_or_default(
                    &mut lookup,
                    "SET_PRICES_TX_FEE",
                    &DEFAULT_SET_PRICES_TX_FEE.to_string(),
                )?;
                validate_tx_fee("SET_PRICES_TX_FEE", fee)
            })(),
            DEFAULT_SET_PRICES_TX_FEE
        );
        warn_if_tx_fee_high(
            "SET_PRICES_TX_FEE",
            set_prices_tx_fee,
            DEFAULT_SET_PRICES_TX_FEE,
        );

        let keeper_tx_fee: u32 = collect_or_default!(
            (|| {
                let fee: u32 = parse_or_default(
                    &mut lookup,
                    "KEEPER_TX_FEE",
                    &DEFAULT_KEEPER_TX_FEE.to_string(),
                )?;
                validate_tx_fee("KEEPER_TX_FEE", fee)
            })(),
            DEFAULT_KEEPER_TX_FEE
        );
        warn_if_tx_fee_high("KEEPER_TX_FEE", keeper_tx_fee, DEFAULT_KEEPER_TX_FEE);

        let price_loop_interval = collect_or_default!(
            (|| {
                let ms: u64 = parse_or_default(
                    &mut lookup,
                    "PRICE_LOOP_MS",
                    &DEFAULT_PRICE_LOOP_MS.to_string(),
                )?;
                validate_loop_ms("PRICE_LOOP_MS", ms)
            })(),
            Duration::from_millis(DEFAULT_PRICE_LOOP_MS)
        );

        // #1292: cross-check the token freshness windows against the refresh
        // interval now that both are known.
        if let Err(error) =
            validate_staleness_above_loop_interval(&price_feed.tokens, price_loop_interval)
        {
            errors.push(EnvError::TokenConfig(error));
        }

        let keeper_loop_interval = collect_or_default!(
            (|| {
                let ms: u64 = parse_or_default(
                    &mut lookup,
                    "KEEPER_LOOP_MS",
                    &DEFAULT_KEEPER_LOOP_MS.to_string(),
                )?;
                validate_loop_ms("KEEPER_LOOP_MS", ms)
            })(),
            Duration::from_millis(DEFAULT_KEEPER_LOOP_MS)
        );

        // Every contract role must point at a different contract. `required`
        // only proves each var is present and non-empty, so pasting one
        // address into two slots (an easy copy/paste slip from a deployment
        // manifest) used to boot cleanly and then fail much later, at RPC
        // simulation time, with a generic contract-level error naming neither
        // variable. Catch it here and name both sides.
        //
        // Values are compared trimmed, so a stray trailing space cannot hide a
        // collision. They are not case-folded: Soroban strkeys are
        // case-sensitive, and a mixed-case value is invalid input that
        // simulation will reject anyway.
        let contract_roles: [(&'static str, &str); 7] = [
            ("ORACLE_CONTRACT_ID", &oracle_contract_id),
            ("ROLE_STORE", &role_store_contract_id),
            ("DATA_STORE", &data_store_contract_id),
            ("ORDER_HANDLER", &order_handler_contract_id),
            ("DEPOSIT_HANDLER", &deposit_handler_contract_id),
            ("WITHDRAWAL_HANDLER", &withdrawal_handler_contract_id),
            ("READER", &reader_contract_id),
        ];
        let mut seen: std::collections::HashMap<&str, &'static str> =
            std::collections::HashMap::new();
        for (var, value) in contract_roles {
            let value = value.trim();
            // A missing/empty value is already reported by `required`; don't
            // pile a duplicate-value error on top of it.
            if value.is_empty() {
                continue;
            }
            match seen.get(value) {
                Some(previous) => errors.push(EnvError::InvalidVar {
                    var,
                    reason: format!(
                        "is set to the same contract ID as {previous} ({value}); each contract \
                         role must point at a distinct contract"
                    ),
                }),
                None => {
                    seen.insert(value, var);
                }
            }
        }

        // A token whose prices go stale before the next price cycle finishes
        // can never be served fresh (#1464).
        for token in &price_feed.tokens {
            if u128::from(token.stale_after_seconds) * 1_000 <= price_loop_interval.as_millis() {
                errors.push(EnvError::InvalidVar {
                    var: "PRICE_LOOP_MS",
                    reason: format!(
                        "{} ms is not shorter than token {}'s stale_after_seconds ({}s), so its \
                         price would be stale before every refresh",
                        price_loop_interval.as_millis(),
                        token.symbol,
                        token.stale_after_seconds
                    ),
                });
            }
        }

        if !errors.is_empty() {
            return Err(EnvErrors(errors));
        }

        let pyth_without_key = pyth_symbols_without_key(&price_feed, pyth_api_key.is_some());
        if !pyth_without_key.is_empty() {
            tracing::warn!(
                event = "pyth_api_key_missing",
                symbols = %pyth_without_key.join(","),
                "PYTH_API_KEY is not set but these tokens use the pyth source; the Hermes \
                 endpoint rejects unauthenticated requests, so every pyth fetch will fail and \
                 these tokens run on their remaining sources"
            );
        }

        Ok(Self {
            bind_addr,
            network,
            network_passphrase,
            stellar_rpc_url,
            horizon_url,
            oracle_contract_id,
            role_store_contract_id,
            data_store_contract_id,
            order_handler_contract_id,
            deposit_handler_contract_id,
            withdrawal_handler_contract_id,
            reader_contract_id,
            keeper_private_key,
            keeper_secret_key,
            keeper_account_id,
            keeper_index,
            admin_api_token,
            pyth_api_key,
            coinbase_base_url,
            binance_base_url,
            pyth_hermes_url,
            min_keeper_balance_xlm,
            set_prices_tx_fee,
            keeper_tx_fee,
            price_loop_interval,
            keeper_loop_interval,
            price_feed,
            source_retry_policies,
            failure_ring_capacity,
        })
    }

    /// Retry policy for `source`, falling back to the default when no
    /// override is configured (#1614).
    pub fn source_retry_policy(&self, source: &str) -> SourceRetryPolicy {
        self.source_retry_policies
            .get(source)
            .copied()
            .unwrap_or_default()
    }
}

/// Rejects a zero fee and a fee above [`MAX_TX_FEE_STROOPS`] (#1463).
fn validate_tx_fee(var: &'static str, fee: u32) -> Result<u32, EnvError> {
    if fee == 0 {
        return Err(EnvError::InvalidVar {
            var,
            reason: "must be greater than 0".to_string(),
        });
    }
    if fee > MAX_TX_FEE_STROOPS {
        return Err(EnvError::InvalidVar {
            var,
            reason: format!(
                "must be at most {MAX_TX_FEE_STROOPS} stroops (1 XLM) per transaction, got {fee}"
            ),
        });
    }
    Ok(fee)
}

/// True when an accepted fee is still far enough above its default that it
/// should be visible in the boot logs (#1463).
fn tx_fee_is_unusually_high(fee: u32, default: u32) -> bool {
    fee > default.saturating_mul(TX_FEE_WARN_MULTIPLIER)
}

fn warn_if_tx_fee_high(var: &'static str, fee: u32, default: u32) {
    if tx_fee_is_unusually_high(fee, default) {
        tracing::warn!(
            var,
            fee_stroops = fee,
            default_stroops = default,
            multiplier = TX_FEE_WARN_MULTIPLIER,
            "inclusion fee is well above its default; it is paid on every submission"
        );
    }
}

/// `MIN_KEEPER_BALANCE_XLM=0` is accepted for local testing, but it turns the
/// balance gate off entirely: `spendable < 0` is false for any funded account
/// (#1462). Only `0` reaches here, since negative values are rejected.
fn balance_gate_disabled(min_keeper_balance_xlm: f64) -> bool {
    min_keeper_balance_xlm <= 0.0
}

fn required(
    lookup: &mut impl FnMut(&str) -> Option<String>,
    var: &'static str,
) -> Result<String, EnvError> {
    lookup(var)
        .filter(|value| !value.trim().is_empty())
        .ok_or(EnvError::MissingVar(var))
}

fn required_any(
    lookup: &mut impl FnMut(&str) -> Option<String>,
    primary: &'static str,
    fallback: &'static str,
) -> Result<String, EnvError> {
    lookup(primary)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| lookup(fallback).filter(|value| !value.trim().is_empty()))
        .ok_or(EnvError::MissingVar(
            "ORACLE_CONTRACT_ID' (or fallback alias 'ORACLE')",
        ))
}

fn parse_or_default<T>(
    lookup: &mut impl FnMut(&str) -> Option<String>,
    var: &'static str,
    default: &str,
) -> Result<T, EnvError>
where
    T: std::str::FromStr,
    T::Err: fmt::Display,
{
    // Treat a set-but-empty (or whitespace-only) value the same as absent,
    // consistent with required() and required_any(). This prevents a
    // config-management tool that renders unset template variables as KEY=
    // from producing a confusing parse error instead of falling back to
    // the default.
    let raw = lookup(var)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string());
    raw.parse::<T>().map_err(|err| EnvError::InvalidVar {
        var,
        reason: err.to_string(),
    })
}

fn validate_hex_key(
    var: &'static str,
    value: String,
    expected_len: usize,
) -> Result<String, EnvError> {
    let bytes = zeroize::Zeroizing::new(hex::decode(&value).map_err(|err| EnvError::InvalidVar {
        var,
        reason: err.to_string(),
    })?);
    if bytes.len() != expected_len {
        return Err(EnvError::InvalidVar {
            var,
            reason: format!("expected {expected_len} bytes, got {}", bytes.len()),
        });
    }
    Ok(value)
}

/// Validate a Stellar strkey (account `G…` / secret seed `S…`) for shape only:
/// 56-char base32 with the expected version prefix. This catches typos and
/// swapped vars at boot; it does not verify the CRC16 or that a secret derives
/// the configured account (those are tracked in the keeper module).
fn validate_strkey(var: &'static str, value: String, prefix: char) -> Result<String, EnvError> {
    let invalid = |reason: String| EnvError::InvalidVar { var, reason };
    if value.len() != 56 {
        return Err(invalid(format!(
            "expected 56 characters, got {}",
            value.len()
        )));
    }
    if !value.starts_with(prefix) {
        return Err(invalid(format!("must start with '{prefix}'")));
    }
    if let Some(bad) = value.chars().find(|c| !matches!(c, 'A'..='Z' | '2'..='7')) {
        return Err(invalid(format!(
            "invalid base32 character '{bad}' (expected A-Z, 2-7)"
        )));
    }
    Ok(value)
}

fn load_price_feed_config(raw: Option<&str>) -> Result<PriceFeedConfig, ConfigError> {
    let raw = raw.unwrap_or(include_str!("../../config/tokens.json"));
    parse_price_feed_config(raw)
}

/// Parse optional `SOURCE_RETRY_CONFIG` JSON: a map of source name to
/// `{ "attempts": u32, "base_delay_ms": u64 }` (#1614). Absent or empty means
/// every source uses [`SourceRetryPolicy::default`].
fn load_source_retry_policies(
    raw: Option<&str>,
) -> Result<std::collections::BTreeMap<String, SourceRetryPolicy>, EnvError> {
    let raw = match raw.map(str::trim) {
        Some(raw) if !raw.is_empty() => raw,
        _ => return Ok(Default::default()),
    };
    let parsed: std::collections::BTreeMap<String, SourceRetryPolicy> =
        serde_json::from_str(raw).map_err(|err| EnvError::InvalidVar {
            var: SOURCE_RETRY_CONFIG_KEY,
            reason: err.to_string(),
        })?;
    for (source, policy) in &parsed {
        if policy.attempts == 0 || policy.attempts > 10 {
            return Err(EnvError::InvalidVar {
                var: SOURCE_RETRY_CONFIG_KEY,
                reason: format!(
                    "source '{source}': attempts must be between 1 and 10, got {}",
                    policy.attempts
                ),
            });
        }
        if policy.base_delay_ms == 0 || policy.base_delay_ms > 60_000 {
            return Err(EnvError::InvalidVar {
                var: SOURCE_RETRY_CONFIG_KEY,
                reason: format!(
                    "source '{source}': base_delay_ms must be between 1 and 60000, got {}",
                    policy.base_delay_ms
                ),
            });
        }
    }
    Ok(parsed)
}

/// Rejects tokens whose freshness window is not longer than one price-feed
/// refresh interval: such a price is stale before the next cycle can replace
/// it, so the keeper would see `prices_stale` permanently (#1292).
fn validate_staleness_above_loop_interval(
    tokens: &[TokenConfig],
    price_loop_interval: Duration,
) -> Result<(), ConfigError> {
    let loop_seconds = price_loop_interval.as_millis() / 1_000;
    for token in tokens {
        if u128::from(token.stale_after_seconds) <= loop_seconds {
            return Err(ConfigError::InvalidToken {
                symbol: token.symbol.clone(),
                reason: format!(
                    "stale_after_seconds ({}) must be greater than PRICE_LOOP_MS ({} ms), \
                     otherwise cached prices go stale before the next refresh",
                    token.stale_after_seconds,
                    price_loop_interval.as_millis()
                ),
            });
        }
    }
    Ok(())
}

/// Parse and validate the `PRICE_FEED_CONFIG` JSON string.
///
/// Expected format:
/// ```json
/// [{"symbol":"BTC","stellar_address":"C...","sources":["binance","coinbase"],"binance_symbol":"BTCUSDT","coinbase_symbol":"BTC"}]
/// ```
pub fn parse_price_feed_config(raw: &str) -> Result<PriceFeedConfig, ConfigError> {
    let tokens = shared_config::parse_token_configs(raw)?;

    // Oracle-specific validation: stellar_address and sources are required.
    for token in &tokens {
        if token.stellar_address.is_empty() {
            return Err(ConfigError::InvalidToken {
                symbol: token.symbol.clone(),
                reason: "stellar_address must not be empty".to_string(),
            });
        }
        // Token prices are written for Soroban token contracts, so the address
        // must be a valid `C…` contract strkey. Rejecting it here (#1202, #970)
        // keeps one bad entry from failing `encode_prices_vec` for the whole
        // `set_prices` batch at runtime.
        if stellar_strkey::Contract::from_string(&token.stellar_address).is_err() {
            return Err(ConfigError::InvalidToken {
                symbol: token.symbol.clone(),
                reason: format!(
                    "stellar_address '{}' is not a valid contract strkey (C…)",
                    token.stellar_address
                ),
            });
        }
        if token.sources.is_empty() {
            return Err(ConfigError::InvalidToken {
                symbol: token.symbol.clone(),
                reason: "sources list must not be empty".to_string(),
            });
        }
        for source in &token.sources {
            if source.is_empty() {
                return Err(ConfigError::InvalidToken {
                    symbol: token.symbol.clone(),
                    reason: "source names must not be empty strings".to_string(),
                });
            }
            match source.as_str() {
                "binance" if token.binance_symbol.is_none() => {
                    return Err(ConfigError::InvalidToken {
                        symbol: token.symbol.clone(),
                        reason: "binance_symbol is required for binance source".to_string(),
                    });
                }
                "coinbase" if token.coinbase_symbol.is_none() => {
                    return Err(ConfigError::InvalidToken {
                        symbol: token.symbol.clone(),
                        reason: "coinbase_symbol is required for coinbase source".to_string(),
                    });
                }
                "pyth" if token.pyth_feed_id.as_deref().unwrap_or("").is_empty() => {
                    return Err(ConfigError::InvalidToken {
                        symbol: token.symbol.clone(),
                        reason: "pyth_feed_id is required for pyth source".to_string(),
                    });
                }
                "fixed" if token.fixed_price.as_deref().unwrap_or("").is_empty() => {
                    return Err(ConfigError::InvalidToken {
                        symbol: token.symbol.clone(),
                        reason: "fixed_price is required for fixed source".to_string(),
                    });
                }
                "fixed" => {
                    // Validate and parse now so malformed values (e.g. "1e30",
                    // "1.0", "-5") are caught at config load rather than
                    // silently failing every price cycle (#1257).
                    if let Err(e) = crate::fixed::fixed_price(token) {
                        return Err(ConfigError::InvalidToken {
                            symbol: token.symbol.clone(),
                            reason: e.to_string(),
                        });
                    }
                }
                "binance" | "coinbase" | "pyth" => {}
                other => {
                    return Err(ConfigError::InvalidToken {
                        symbol: token.symbol.clone(),
                        reason: format!("unsupported source '{other}'"),
                    });
                }
            }
        }
        if token.min_sources == 0 {
            return Err(ConfigError::InvalidToken {
                symbol: token.symbol.clone(),
                reason: "min_sources must be greater than zero".to_string(),
            });
        }
        if token.min_sources > token.sources.len() {
            return Err(ConfigError::InvalidToken {
                symbol: token.symbol.clone(),
                reason: format!(
                    "min_sources ({}) exceeds number of configured sources ({})",
                    token.min_sources,
                    token.sources.len()
                ),
            });
        }
        // #1292: the oracle contract rejects a SignedPrice older than 300 s,
        // so a wider freshness window makes every batch for this token revert.
        if token.stale_after_seconds > MAX_STALE_AFTER_SECONDS {
            return Err(ConfigError::InvalidToken {
                symbol: token.symbol.clone(),
                reason: format!(
                    "stale_after_seconds ({}) must not exceed {}s: the oracle contract \
                     rejects prices older than 300s",
                    token.stale_after_seconds, MAX_STALE_AFTER_SECONDS
                ),
            });
        }
        // Warn when min_sources is too low to enable meaningful cross-source
        // deviation checks: a single responding source passes any price through
        // with no outlier protection (#503).
        if token.sources.len() >= 2 && token.min_sources * 2 <= token.sources.len() {
            tracing::warn!(
                symbol = %token.symbol,
                min_sources = token.min_sources,
                sources = token.sources.len(),
                "min_sources is less than half the configured sources — \
                 a single source can push a price without cross-source validation"
            );
        }
        if outlier_rejection_can_degrade(token) {
            tracing::warn!(
                event = "outlier_rejection_can_degrade",
                symbol = %token.symbol,
                min_sources = token.min_sources,
                sources = token.sources.len(),
                "one source outage leaves this token aggregating two prices, where the outlier \
                 filter cannot reject anything; raise min_sources to 3 or watch \
                 oracle_token_sources_available"
            );
        }
        // #1553: min_sources equal to the source count leaves no slack for the
        // outlier filter — rejecting any source fails the cycle.
        if token.sources.len() >= 2 && token.min_sources == token.sources.len() {
            tracing::warn!(
                event = "min_sources_no_outlier_slack",
                symbol = %token.symbol,
                min_sources = token.min_sources,
                sources = token.sources.len(),
                "min_sources equals the number of configured sources, so the outlier filter \
                 cannot reject any source without failing the cycle; lower min_sources to \
                 leave room for outlier rejection"
            );
        }
    }

    Ok(PriceFeedConfig { tokens })
}

#[cfg(test)]
impl Config {
    /// Minimal Config with dummy values — for unit tests that need an AppState
    /// but don't exercise any network or crypto paths.
    pub fn default_for_tests() -> Self {
        Self {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            network: Network::Testnet,
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            stellar_rpc_url: "http://localhost:8000".to_string(),
            horizon_url: "http://localhost:8001".to_string(),
            oracle_contract_id: String::new(),
            role_store_contract_id: String::new(),
            data_store_contract_id: String::new(),
            order_handler_contract_id: String::new(),
            deposit_handler_contract_id: String::new(),
            withdrawal_handler_contract_id: String::new(),
            reader_contract_id: String::new(),
            keeper_private_key: None,
            keeper_secret_key: None,
            keeper_account_id: String::new(),
            keeper_index: 0,
            admin_api_token: None,
            pyth_api_key: None,
            coinbase_base_url: COINBASE_EXCHANGE_RATES_URL.to_string(),
            binance_base_url: BINANCE_TICKER_PRICE_URL.to_string(),
            pyth_hermes_url: PYTH_HERMES_URL.to_string(),
            min_keeper_balance_xlm: 1.0,
            set_prices_tx_fee: DEFAULT_SET_PRICES_TX_FEE,
            keeper_tx_fee: DEFAULT_KEEPER_TX_FEE,
            price_loop_interval: std::time::Duration::from_secs(10),
            keeper_loop_interval: std::time::Duration::from_secs(10),
            price_feed: PriceFeedConfig { tokens: vec![] },
            source_retry_policies: Default::default(),
            failure_ring_capacity: crate::state::FAILURE_RING_CAPACITY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    const VALID_JSON: &str = r#"[
        {"symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance","coinbase"],"binance_symbol":"BTCUSDT","coinbase_symbol":"BTC"},
        {"symbol":"ETH","stellar_address":"CAJ6BZKGFT47ALGMVFZZGAOXBV2RWIVYVCU4WJCQIURKRNXU346RWVAU","sources":["binance"],"binance_symbol":"ETHUSDT","min_sources":1}
    ]"#;

    #[test]
    fn env_errors_exit_summary_lists_every_problem_and_code() {
        let errs = EnvErrors(vec![
            EnvError::MissingVar("ROLE_STORE"),
            EnvError::InvalidVar {
                var: "PRICE_LOOP_MS",
                reason: "out of range".to_string(),
            },
        ]);
        let summary = errs.exit_summary(78);
        assert!(summary.contains("exit code 78"));
        assert!(summary.contains("2 configuration problem(s)"));
        assert!(summary.contains("1. "));
        assert!(summary.contains("2. "));
    }

    #[test]
    fn network_as_str_returns_expected_wire_values() {
        assert_eq!(Network::Testnet.as_str(), "testnet");
        assert_eq!(Network::Mainnet.as_str(), "mainnet");
        assert_eq!(Network::Testnet.to_string(), "testnet");
        assert_eq!(Network::Mainnet.to_string(), "mainnet");
        assert_eq!("testnet".parse::<Network>().unwrap(), Network::Testnet);
        assert_eq!("mainnet".parse::<Network>().unwrap(), Network::Mainnet);
    }

    #[test]
    fn secret_string_never_leaks_through_debug_display_or_serde() {
        let secret = "SCVXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX";
        let value = SecretString::new(secret.to_string());

        assert_eq!(format!("{:?}", value), "<redacted>");
        assert_eq!(format!("{}", value), "<redacted>");
        assert_eq!(serde_json::to_string(&value).unwrap(), "\"<redacted>\"");
    }

    #[test]
    fn parse_or_default_uses_value_when_set() {
        let mut env = HashMap::new();
        env.insert("TEST_VAR".to_string(), "42".to_string());
        let result =
            parse_or_default::<u64>(&mut |key| env.get(key).cloned(), "TEST_VAR", "10").unwrap();
        assert_eq!(result, 42);
    }

    #[test]
    fn parse_or_default_uses_default_when_absent() {
        let env: HashMap<String, String> = HashMap::new();
        let result =
            parse_or_default::<u64>(&mut |key| env.get(key).cloned(), "TEST_VAR", "10").unwrap();
        assert_eq!(result, 10);
    }

    #[test]
    fn parse_or_default_rejects_invalid_value() {
        let mut env = HashMap::new();
        env.insert("TEST_VAR".to_string(), "not_a_number".to_string());
        let err = parse_or_default::<u64>(&mut |key| env.get(key).cloned(), "TEST_VAR", "10")
            .unwrap_err();
        assert!(matches!(
            err,
            EnvError::InvalidVar {
                var: "TEST_VAR",
                ..
            }
        ));
    }

    /// Closes #562: empty-string env var should fall back to default,
    /// consistent with required()/required_any() treating empty as unset.
    #[test]
    fn parse_or_default_uses_default_when_empty_string() {
        let mut env = HashMap::new();
        env.insert("TEST_VAR".to_string(), "".to_string());
        let result =
            parse_or_default::<u64>(&mut |key| env.get(key).cloned(), "TEST_VAR", "10").unwrap();
        assert_eq!(result, 10);
    }

    /// Closes #562: whitespace-only env var should also fall back to default.
    #[test]
    fn parse_or_default_uses_default_when_whitespace_only() {
        let mut env = HashMap::new();
        env.insert("TEST_VAR".to_string(), "   ".to_string());
        let result =
            parse_or_default::<u64>(&mut |key| env.get(key).cloned(), "TEST_VAR", "10").unwrap();
        assert_eq!(result, 10);
    }

    #[test]
    fn parse_or_default_parses_socket_addr() {
        let mut env = HashMap::new();
        env.insert("BIND_ADDR".to_string(), "127.0.0.1:3000".to_string());
        let result = parse_or_default::<std::net::SocketAddr>(
            &mut |key| env.get(key).cloned(),
            "BIND_ADDR",
            "0.0.0.0:8080",
        )
        .unwrap();
        assert_eq!(result.port(), 3000);
    }

    #[test]
    fn config_from_lookup_uses_production_price_base_urls_by_default() {
        let env = valid_env();

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(
            cfg.coinbase_base_url,
            crate::coinbase::COINBASE_EXCHANGE_RATES_URL
        );
        assert_eq!(
            cfg.binance_base_url,
            crate::binance::BINANCE_TICKER_PRICE_URL
        );
    }

    #[test]
    fn config_from_lookup_overrides_price_base_urls_from_env() {
        let mut env = valid_env();
        env.insert(
            "COINBASE_BASE_URL",
            "http://127.0.0.1:9001/coinbase".to_string(),
        );
        env.insert(
            "BINANCE_BASE_URL",
            "http://127.0.0.1:9002/binance".to_string(),
        );

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(cfg.coinbase_base_url, "http://127.0.0.1:9001/coinbase");
        assert_eq!(cfg.binance_base_url, "http://127.0.0.1:9002/binance");
    }

    #[test]
    fn config_from_lookup_ignores_blank_price_base_url_overrides() {
        let mut env = valid_env();
        env.insert("COINBASE_BASE_URL", "   ".to_string());
        env.insert("BINANCE_BASE_URL", String::new());

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(
            cfg.coinbase_base_url,
            crate::coinbase::COINBASE_EXCHANGE_RATES_URL
        );
        assert_eq!(
            cfg.binance_base_url,
            crate::binance::BINANCE_TICKER_PRICE_URL
        );
    }

    #[test]
    fn config_from_lookup_uses_default_bind_addr_when_unset() {
        let env = valid_env();
        assert!(!env.contains_key("BIND_ADDR"));

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(
            cfg.bind_addr,
            DEFAULT_BIND_ADDR.parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[test]
    fn parse_valid_config() {
        let cfg = parse_price_feed_config(VALID_JSON).unwrap();
        assert_eq!(cfg.tokens.len(), 2);
        assert_eq!(cfg.tokens[0].symbol, "BTC");
        assert_eq!(cfg.tokens[0].sources, vec!["binance", "coinbase"]);
        assert_eq!(cfg.tokens[1].symbol, "ETH");
        assert_eq!(cfg.tokens[1].sources, vec!["binance"]);
    }

    #[test]
    fn reject_malformed_json() {
        let err = parse_price_feed_config("{not json}").unwrap_err();
        assert!(matches!(err, ConfigError::MalformedJson(_)));
    }

    #[test]
    fn reject_empty_token_list() {
        let err = parse_price_feed_config("[]").unwrap_err();
        assert!(matches!(err, ConfigError::EmptyTokenList));
    }

    #[test]
    fn reject_token_with_empty_symbol() {
        let json = r#"[{"symbol":"","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["binance"],"binance_symbol":"BTCUSDT"}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    #[test]
    fn reject_token_with_empty_stellar_address() {
        let json = r#"[{"symbol":"BTC","stellar_address":"","sources":["binance"],"binance_symbol":"BTCUSDT"}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidToken { ref symbol, .. } if symbol == "BTC"
        ));
    }

    /// #1202 — a valid `G…` account strkey is not a token contract address.
    #[test]
    fn reject_token_with_account_stellar_address() {
        let account = "GAAZI4TCR3TY5OJHCTJC2A4QSY6CJWJH5IAJTGKIN2ER7LBNVKOCCWN7";
        assert!(stellar_strkey::ed25519::PublicKey::from_string(account).is_ok());
        let json = format!(
            r#"[{{"symbol":"BTC","stellar_address":"{account}","sources":["binance"],"binance_symbol":"BTCUSDT"}}]"#
        );
        let err = parse_price_feed_config(&json).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidToken { ref symbol, ref reason }
                if symbol == "BTC" && reason.contains("contract strkey")
        ));
    }

    /// #1202 — placeholder / malformed addresses are rejected at load time.
    #[test]
    fn reject_token_with_malformed_stellar_address() {
        for bad in [
            "CBTCADDR",
            "not-a-strkey",
            "CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKEA",
        ] {
            let json = format!(
                r#"[{{"symbol":"BTC","stellar_address":"{bad}","sources":["binance"],"binance_symbol":"BTCUSDT"}}]"#
            );
            let err = parse_price_feed_config(&json).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::InvalidToken { ref symbol, ref reason }
                        if symbol == "BTC" && reason.contains("contract strkey")
                ),
                "expected rejection for {bad}"
            );
        }
    }

    /// #1202 — the embedded default tokens.json must still load.
    #[test]
    fn embedded_tokens_json_has_valid_contract_addresses() {
        parse_price_feed_config(include_str!("../../config/tokens.json"))
            .expect("config/tokens.json must parse with valid contract strkeys");
    }

    /// #1443 — the committed tokens.json is the price-feed fallback whenever
    /// PRICE_FEED_CONFIG is unset, and is only parsed at boot. These are the
    /// invariants a bad edit would break while still compiling cleanly.
    #[test]
    fn embedded_tokens_json_invariants() {
        let config = parse_price_feed_config(include_str!("../../config/tokens.json"))
            .expect("config/tokens.json must parse");
        assert!(!config.tokens.is_empty(), "tokens.json lists no tokens");

        let mut symbols = std::collections::HashSet::new();
        let mut addresses = std::collections::HashSet::new();
        for token in &config.tokens {
            let symbol = &token.symbol;
            assert!(symbols.insert(symbol.clone()), "duplicate symbol {symbol}");
            assert!(
                addresses.insert(token.stellar_address.clone()),
                "duplicate stellar_address for {symbol}"
            );
            assert!(
                token.min_sources >= 1 && token.min_sources <= token.sources.len(),
                "{symbol}: min_sources {} must be between 1 and its {} sources",
                token.min_sources,
                token.sources.len()
            );

            if token.sources.iter().any(|source| source == "fixed") {
                let Some(raw) = token.fixed_price.as_deref() else {
                    panic!("{symbol}: uses the fixed source but has no fixed_price");
                };
                let price: i128 = raw.parse().expect("fixed_price must be an integer");
                // 1e30 precision: anything outside $0.000001..$1,000,000 is a
                // wrong number of zeros, not a real price.
                let min = crate::FLOAT_PRECISION / 1_000_000;
                let max = crate::FLOAT_PRECISION * 1_000_000;
                assert!(
                    (min..=max).contains(&price),
                    "{symbol}: fixed_price {raw} is outside the expected 1e30-scaled range"
                );
            }
        }
    }

    #[test]
    fn reject_token_with_empty_sources() {
        let json = r#"[{"symbol":"BTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":[]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidToken { ref symbol, .. } if symbol == "BTC"
        ));
    }

    #[test]
    fn per_token_source_list_preserved() {
        let json = r#"[
            {"symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance"],"binance_symbol":"BTCUSDT","min_sources":1},
            {"symbol":"ETH","stellar_address":"CAJ6BZKGFT47ALGMVFZZGAOXBV2RWIVYVCU4WJCQIURKRNXU346RWVAU","sources":["coinbase"],"coinbase_symbol":"ETH","min_sources":1}
        ]"#;
        let cfg = parse_price_feed_config(json).unwrap();
        assert_eq!(cfg.tokens[0].sources, vec!["binance"]);
        assert_eq!(cfg.tokens[1].sources, vec!["coinbase"]);
    }

    // ── #324 acceptance criteria ──────────────────────────────────────────────

    /// #324 — empty array → EmptyTokenList.
    #[test]
    fn parse_token_configs_empty_array_returns_empty_token_list() {
        let err = parse_price_feed_config("[]").unwrap_err();
        assert!(matches!(err, ConfigError::EmptyTokenList));
    }

    /// #324 — entry with empty symbol → InvalidToken.
    #[test]
    fn parse_token_configs_empty_symbol_returns_invalid_token() {
        let json = r#"[{"symbol":"","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["binance"]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    #[test]
    fn reject_missing_coinbase_symbol() {
        let json = r#"[{"symbol":"TWBTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["coinbase"]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    /// #324 — missing stellar_address → InvalidToken (required field).
    #[test]
    fn parse_token_configs_missing_stellar_address_returns_invalid_token() {
        let json = r#"[{"symbol":"BTC","stellar_address":"","sources":["binance"]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { ref symbol, .. } if symbol == "BTC"));
    }

    #[test]
    fn reject_missing_binance_symbol() {
        let json = r#"[{"symbol":"TWBTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["binance"]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    #[test]
    fn reject_missing_pyth_feed_id() {
        let json = r#"[{"symbol":"TWBTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["pyth"]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    #[test]
    fn reject_empty_pyth_feed_id() {
        let json = r#"[{"symbol":"TWBTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["pyth"],"pyth_feed_id":""}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    #[test]
    fn reject_missing_fixed_price() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["fixed"]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    #[test]
    fn reject_empty_fixed_price() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["fixed"],"fixed_price":""}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { .. }));
    }

    #[test]
    fn reject_fixed_price_float_string() {
        // "1.0" passes is_some() but parse::<i128>() fails (#1257).
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CADDR","sources":["fixed"],"fixed_price":"1.0"}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { ref symbol, .. } if symbol == "TUSDC"));
    }

    #[test]
    fn reject_fixed_price_negative() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CADDR","sources":["fixed"],"fixed_price":"-1"}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { ref symbol, .. } if symbol == "TUSDC"));
    }

    #[test]
    fn reject_fixed_price_scientific_notation() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CADDR","sources":["fixed"],"fixed_price":"1e30"}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { ref symbol, .. } if symbol == "TUSDC"));
    }

    #[test]
    fn accept_valid_fixed_price() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["fixed"],"fixed_price":"10000000","min_sources":1}]"#;
        let result = parse_price_feed_config(json);
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[test]
    fn per_source_rejects_unsupported_source() {
        let json = r#"[{"symbol":"BTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["kraken"]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { ref symbol, .. } if symbol == "BTC"));
    }

    #[test]
    fn per_source_rejects_empty_source_name() {
        let json = r#"[{"symbol":"BTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":[""]}]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidToken { ref symbol, .. } if symbol == "BTC"));
    }

    #[test]
    fn reject_min_sources_exceeds_sources_length() {
        let json = r#"[
            {"symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance"],"binance_symbol":"BTCUSDT","min_sources":2}
        ]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidToken { ref symbol, ref reason, .. }
                if symbol == "BTC" && reason.contains("min_sources")
        ));
    }

    /// #1561 - two tokens sharing a symbol are conflicting configs and must be rejected.
    #[test]
    fn reject_conflicting_token_configurations() {
        let json = r#"[
            {"symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance"],"binance_symbol":"BTCUSDT"},
            {"symbol":"BTC","stellar_address":"CAJ6BZKGFT47ALGMVFZZGAOXBV2RWIVYVCU4WJCQIURKRNXU346RWVAU","sources":["binance"],"binance_symbol":"ETHUSDT"}
        ]"#;
        let err = parse_price_feed_config(json).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidToken { ref reason, .. } if reason.contains("duplicate symbol")
        ));
    }
    #[test]
    fn accept_min_sources_equal_to_sources_length() {
        let json = r#"[
            {"symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance"],"binance_symbol":"BTCUSDT","min_sources":1}
        ]"#;
        let cfg = parse_price_feed_config(json).unwrap();
        assert_eq!(cfg.tokens.len(), 1);
        assert_eq!(cfg.tokens[0].min_sources, 1);
    }

    #[test]
    fn accept_min_sources_less_than_sources_length() {
        let json = r#"[
            {"symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance","coinbase"],"binance_symbol":"BTCUSDT","coinbase_symbol":"BTC","min_sources":1}
        ]"#;
        let cfg = parse_price_feed_config(json).unwrap();
        assert_eq!(cfg.tokens.len(), 1);
        assert_eq!(cfg.tokens[0].min_sources, 1);
    }

    #[test]
    fn parse_current_testnet_shape() {
        let json = r#"[
            {"symbol":"TUSDC","display_symbol":"USDC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["fixed"],"fixed_price":"1000000000000000000000000000000","min_sources":1},
            {"symbol":"TWBTC","display_symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance","coinbase","pyth"],"binance_symbol":"BTCUSDT","coinbase_symbol":"BTC","pyth_feed_id":"e62df6c8b4a85fe1a67db44dc12de5db330f7ac66b72dc658afedf0f4a415b43","min_sources":2}
        ]"#;
        let cfg = parse_price_feed_config(json).unwrap();
        assert_eq!(cfg.tokens[0].display_symbol(), "USDC");
        assert_eq!(cfg.tokens[1].coinbase_symbol.as_deref(), Some("BTC"));
    }

    #[test]
    fn load_price_feed_config_uses_env_when_set() {
        let json = r#"[{"symbol":"BTC","stellar_address":"CBAN5YU3KRDKPTQ2H76D6S7HQFPRBGUD524F65BUM2RQCITPTRLKWKES","sources":["binance"],"binance_symbol":"BTCUSDT","min_sources":1}]"#;
        let cfg = load_price_feed_config(Some(json)).unwrap();
        assert_eq!(cfg.tokens.len(), 1);
        assert_eq!(cfg.tokens[0].symbol, "BTC");
    }

    #[test]
    fn load_price_feed_config_falls_back_to_file() {
        let cfg = load_price_feed_config(None).unwrap();
        assert!(!cfg.tokens.is_empty());
    }

    fn valid_env() -> HashMap<&'static str, String> {
        HashMap::from([
            ("STELLAR_NETWORK", "testnet".to_string()),
            (
                "ORACLE_CONTRACT_ID",
                "CBEMTV23SIJJBIST3V5HTMWHR4MHYGHNBIG4M26U4LGUJTWZXTFSVQEY".to_string(),
            ),
            (
                "ROLE_STORE",
                "CBSUAIAMIFFS4AXQYZ7KR7FNO7IMKAPS5WF4DXANVXDTPKH2F7YUIN6Q".to_string(),
            ),
            (
                "DATA_STORE",
                "CCZ3VKBEDLNBO2JM3EXL3SNBDJOV5BTN52FVQPER7F6D5GCE53PITQ3J".to_string(),
            ),
            (
                "ORDER_HANDLER",
                "CC35OFZVWUTAZPV3B6UKSDVAVORZEWUUMOMTHO33H4YR4C5FKPEFODKY".to_string(),
            ),
            (
                "DEPOSIT_HANDLER",
                "CDWOFIP4YQJGMCYAOWLSRBAWN2OTJUG2I5WOFC32O2TX2SRU56RWBE5C".to_string(),
            ),
            (
                "WITHDRAWAL_HANDLER",
                "CCA5HRHMG6E6BVYRICSLZ5CK5KNPAAKXQ7XWDM34WWVGNHWHA26GRVVE".to_string(),
            ),
            (
                "READER",
                "CC6OZUHF3LVO6PNP3V2EB36ORB3YSVYSH3LWD3RFLO4NUO3BYCXSWSYC".to_string(),
            ),
            (
                "KEEPER_PRIVATE_KEY",
                "1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            ),
            (
                "KEEPER_SECRET_KEY",
                "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV".to_string(),
            ),
            (
                "KEEPER_ACCOUNT_ID",
                "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7".to_string(),
            ),
            (
                "ADMIN_API_TOKEN",
                "test-admin-token-0123456789abcdef".to_string(),
            ),
        ])
    }

    // ── distinct contract roles ───────────────────────────────────────────────

    /// Flattens `EnvErrors` into one string per entry so a test can assert on
    /// which variables were reported.
    fn error_messages(err: &EnvErrors) -> Vec<String> {
        match err {
            EnvErrors(list) => list.iter().map(|e| e.to_string()).collect(),
        }
    }

    #[test]
    fn distinct_contract_ids_boot_cleanly() {
        let env = valid_env();
        assert!(
            Config::from_lookup(|key| env.get(key).cloned()).is_ok(),
            "seven distinct contract IDs must not trip the duplicate check"
        );
    }

    #[test]
    fn duplicate_contract_ids_are_rejected_at_boot_naming_both_vars() {
        let mut env = valid_env();
        // The realistic operator slip: ORDER_HANDLER copy-pasted over
        // DEPOSIT_HANDLER.
        let shared = env.get("ORDER_HANDLER").unwrap().clone();
        env.insert("DEPOSIT_HANDLER", shared.clone());

        let err = Config::from_lookup(|key| env.get(key).cloned())
            .expect_err("duplicate contract IDs must fail at boot");

        let messages = error_messages(&err);
        assert_eq!(messages.len(), 1, "expected one error, got {messages:?}");
        let message = &messages[0];
        assert!(
            message.contains("DEPOSIT_HANDLER"),
            "error must name the offending var: {message}"
        );
        assert!(
            message.contains("ORDER_HANDLER"),
            "error must name the var it collides with: {message}"
        );
        assert!(
            message.contains(&shared),
            "error must quote the duplicated ID: {message}"
        );
    }

    #[test]
    fn every_contract_role_pair_is_checked() {
        // Whichever var is overwritten with another var's value, the boot must
        // fail — the check is not limited to one hand-picked pair.
        let vars = [
            "ORACLE_CONTRACT_ID",
            "ROLE_STORE",
            "DATA_STORE",
            "ORDER_HANDLER",
            "DEPOSIT_HANDLER",
            "WITHDRAWAL_HANDLER",
            "READER",
        ];
        for (i, target) in vars.iter().enumerate() {
            let source = vars[(i + 1) % vars.len()];
            let mut env = valid_env();
            let value = env.get(source).unwrap().clone();
            env.insert(*target, value);

            let err = Config::from_lookup(|key| env.get(key).cloned())
                .expect_err(&format!("{target} == {source} must fail at boot"));
            let messages = error_messages(&err);
            assert_eq!(
                messages.len(),
                1,
                "{target} == {source}: expected one error, got {messages:?}"
            );
            assert!(
                messages[0].contains(target) && messages[0].contains(source),
                "{target} == {source}: error must name both vars, got {}",
                messages[0]
            );
        }
    }

    #[test]
    fn duplicate_detection_ignores_surrounding_whitespace() {
        let mut env = valid_env();
        let order_handler = env.get("ORDER_HANDLER").unwrap().clone();
        env.insert("READER", format!("  {order_handler}  "));

        let err = Config::from_lookup(|key| env.get(key).cloned())
            .expect_err("trailing whitespace must not hide a collision");
        let messages = error_messages(&err);
        assert!(
            messages[0].contains("READER"),
            "error must name the offending var: {messages:?}"
        );
    }

    #[test]
    fn missing_contract_id_is_reported_once_not_as_a_duplicate() {
        let mut env = valid_env();
        env.remove("READER");

        let err = Config::from_lookup(|key| env.get(key).cloned())
            .expect_err("a missing var must still fail");
        let messages = error_messages(&err);
        assert_eq!(
            messages.len(),
            1,
            "an absent var should not also be reported as a duplicate: {messages:?}"
        );
        assert!(
            messages[0].contains("READER"),
            "error must name the missing var: {messages:?}"
        );
    }

    #[test]
    fn config_from_lookup_uses_testnet_defaults_and_token_file_fallback() {
        let env = valid_env();
        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(cfg.network, Network::Testnet);
        assert_eq!(cfg.stellar_rpc_url, TESTNET_RPC_URL);
        // #1169 — pin the literal so the default can't regress to a non-RPC host.
        assert_eq!(cfg.stellar_rpc_url, "https://soroban-testnet.stellar.org");
        assert_eq!(cfg.network_passphrase, TESTNET_PASSPHRASE);
        assert_eq!(
            cfg.price_loop_interval,
            Duration::from_millis(DEFAULT_PRICE_LOOP_MS)
        );
        assert!(!cfg.price_feed.tokens.is_empty());
    }

    #[test]
    fn config_from_lookup_uses_source_url_overrides() {
        let mut env = valid_env();
        env.insert("COINBASE_BASE_URL", "http://coinbase.mock/".to_string());
        env.insert("BINANCE_BASE_URL", "http://binance.mock/".to_string());
        env.insert("PYTH_HERMES_URL", "http://pyth.mock/".to_string());

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(cfg.coinbase_base_url, "http://coinbase.mock/");
        assert_eq!(cfg.binance_base_url, "http://binance.mock/");
        assert_eq!(cfg.pyth_hermes_url, "http://pyth.mock/");
    }

    #[test]
    fn config_from_lookup_names_missing_required_var() {
        let mut env = valid_env();
        env.remove("KEEPER_PRIVATE_KEY");

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();
        assert_eq!(err.0[0], EnvError::MissingVar("KEEPER_PRIVATE_KEY"));
        assert!(err.to_string().contains("KEEPER_PRIVATE_KEY"));
    }

    #[test]
    fn validate_strkey_accepts_s_prefixed() {
        let value = "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV";
        let value = "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT";
        let result = validate_strkey("KEEPER_SECRET_KEY", value.to_string(), 'S');
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), value);
    }

    #[test]
    fn validate_strkey_rejects_g_prefixed_for_secret() {
        let value = "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7";
        let result = validate_strkey("KEEPER_SECRET_KEY", value.to_string(), 'S');
        assert!(result.is_err());
    }

    #[test]
    fn validate_strkey_rejects_wrong_length() {
        let value = "SAUHMC";
        let result = validate_strkey("KEEPER_SECRET_KEY", value.to_string(), 'S');
        assert!(result.is_err());
    }

    #[test]
    fn validate_strkey_rejects_invalid_base32_chars() {
        let value = "0AUHMCMUP5FZO5675W3ISZ6E6CNYJGXBUW5WANE2JR4TGAARYCTSCB";
        let result = validate_strkey("KEEPER_SECRET_KEY", value.to_string(), 'S');
        assert!(result.is_err());
    }

    #[test]
    fn validate_strkey_accepts_g_prefixed() {
        let value = "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7";
        let result = validate_strkey("KEEPER_ACCOUNT_ID", value.to_string(), 'G');
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), value);
    }

    #[test]
    fn validate_strkey_rejects_s_prefixed_for_account() {
        let value = "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV";
        let value = "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT";
        let result = validate_strkey("KEEPER_ACCOUNT_ID", value.to_string(), 'G');
        assert!(result.is_err());
    }

    #[test]
    fn validate_hex_key_accepts_64_hex_chars() {
        let value = "1111111111111111111111111111111111111111111111111111111111111111";
        let result = validate_hex_key("KEEPER_PRIVATE_KEY", value.to_string(), 32);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), value);
    }

    #[test]
    fn validate_hex_key_rejects_non_hex() {
        let value = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
        let result = validate_hex_key("KEEPER_PRIVATE_KEY", value.to_string(), 32);
        assert!(result.is_err());
    }

    #[test]
    fn validate_hex_key_rejects_wrong_length() {
        let value = "11111111111111111111111111111111";
        let result = validate_hex_key("KEEPER_PRIVATE_KEY", value.to_string(), 32);
        assert!(result.is_err());
    }

    #[test]
    fn config_from_lookup_rejects_malformed_keeper_account() {
        let mut env = valid_env();
        env.insert("KEEPER_ACCOUNT_ID", "not-a-strkey".to_string());

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(matches!(
            &err.0[0],
            EnvError::InvalidVar {
                var: "KEEPER_ACCOUNT_ID",
                ..
            }
        ));
    }

    #[test]
    fn config_from_lookup_rejects_account_with_secret_prefix() {
        let mut env = valid_env();
        env.insert(
            "KEEPER_ACCOUNT_ID",
            "SBTINLKVKI6TNGJB3WC34ILDIKSJM5RVLZDCQJ4KLMXENSWCADKVM6CV".to_string(),
            "SAIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIRDBNT".to_string(),
        );

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(matches!(
            &err.0[0],
            EnvError::InvalidVar {
                var: "KEEPER_ACCOUNT_ID",
                ..
            }
        ));
    }

    #[test]
    fn config_from_lookup_rejects_secret_key_with_account_prefix() {
        let mut env = valid_env();
        // A G-prefixed value in the secret slot is a classic swapped-var typo.
        env.insert(
            "KEEPER_SECRET_KEY",
            "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7".to_string(),
        );

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(matches!(
            &err.0[0],
            EnvError::InvalidVar {
                var: "KEEPER_SECRET_KEY",
                ..
            }
        ));
    }

    #[test]
    fn config_from_lookup_rejects_short_or_placeholder_admin_token() {
        for bad in ["short-token", ADMIN_API_TOKEN_PLACEHOLDER] {
            let mut env = valid_env();
            env.insert("ADMIN_API_TOKEN", bad.to_string());
            let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();
            assert!(
                err.0.iter().any(|e| matches!(
                    e,
                    EnvError::InvalidVar {
                        var: "ADMIN_API_TOKEN",
                        ..
                    }
                )),
                "{bad:?} must be rejected: {:?}",
                err.0
            );
            // The token value itself must never appear in the error.
            assert!(!format!("{:?}", err.0).contains("short-token"));
        }
    }

    #[test]
    fn config_from_lookup_accepts_long_admin_token() {
        let mut env = valid_env();
        env.insert("ADMIN_API_TOKEN", "a".repeat(MIN_ADMIN_API_TOKEN_LEN));
        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();
        assert!(cfg.admin_api_token.is_some());
    }

    #[test]
    fn config_from_lookup_admin_token_is_optional() {
        let mut env = valid_env();
        env.remove("ADMIN_API_TOKEN");

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert!(cfg.admin_api_token.is_none());
    }

    #[test]
    fn config_from_lookup_accepts_deployed_oracle_alias_on_testnet() {
        let mut env = valid_env();
        let oracle = env.remove("ORACLE_CONTRACT_ID").unwrap();
        env.insert("ORACLE", oracle.clone());

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(cfg.oracle_contract_id, oracle);
    }

    #[test]
    fn config_from_lookup_requires_explicit_mainnet_rpc() {
        let mut env = valid_env();
        env.insert("STELLAR_NETWORK", "mainnet".to_string());
        env.remove("STELLAR_RPC_URL");

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert_eq!(err.0[0], EnvError::MissingVar("STELLAR_RPC_URL"));
    }

    #[test]
    fn config_from_env_names_missing_required_var() {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
        let keys = [
            "STELLAR_NETWORK",
            "ORACLE_CONTRACT_ID",
            "ROLE_STORE",
            "DATA_STORE",
            "ORDER_HANDLER",
            "DEPOSIT_HANDLER",
            "WITHDRAWAL_HANDLER",
            "READER",
            "KEEPER_PRIVATE_KEY",
            "KEEPER_SECRET_KEY",
            "KEEPER_ACCOUNT_ID",
            "ADMIN_API_TOKEN",
        ];
        let original: Vec<_> = keys
            .iter()
            .map(|key| (*key, std::env::var(key).ok()))
            .collect();

        for key in keys {
            std::env::remove_var(key);
        }
        for (key, value) in valid_env() {
            std::env::set_var(key, value);
        }
        std::env::remove_var("KEEPER_PRIVATE_KEY");

        let err = Config::from_env().unwrap_err();

        for (key, value) in original {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }

        assert!(err
            .0
            .iter()
            .any(|e| matches!(e, EnvError::MissingVar("KEEPER_PRIVATE_KEY"))));
    }

    #[test]
    fn config_from_lookup_rejects_invalid_stellar_network() {
        let mut env = valid_env();
        env.insert("STELLAR_NETWORK", "staging".to_string());

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        match &err.0[0] {
            EnvError::InvalidVar { var, reason } => {
                assert_eq!(*var, "STELLAR_NETWORK");
                assert!(
                    reason.contains("unknown network"),
                    "error should mention unknown network, got: {}",
                    reason
                );
                assert!(
                    reason.contains("staging"),
                    "error should mention the invalid value 'staging'"
                );
            }
            other => panic!("expected InvalidVar error, got: {:?}", other),
        }
    }

    #[test]
    fn config_from_lookup_reports_multiple_missing_vars() {
        let mut env = valid_env();
        env.remove("ROLE_STORE");
        env.remove("DATA_STORE");
        env.remove("ORDER_HANDLER");

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(
            err.0.len() >= 3,
            "expected at least 3 errors, got {}",
            err.0.len()
        );
        let vars: Vec<&str> = err
            .0
            .iter()
            .filter_map(|e| match e {
                EnvError::MissingVar(var) => Some(*var),
                _ => None,
            })
            .collect();
        assert!(vars.contains(&"ROLE_STORE"), "missing ROLE_STORE");
        assert!(vars.contains(&"DATA_STORE"), "missing DATA_STORE");
        assert!(vars.contains(&"ORDER_HANDLER"), "missing ORDER_HANDLER");
    }

    #[test]
    fn config_from_lookup_reports_multiple_invalid_vars() {
        let mut env = valid_env();
        env.insert("KEEPER_PRIVATE_KEY", "not-hex".to_string());
        env.insert("KEEPER_ACCOUNT_ID", "not-a-strkey".to_string());

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(
            err.0.len() >= 2,
            "expected at least 2 errors, got {}",
            err.0.len()
        );
    }

    #[test]
    fn config_from_lookup_rejects_zero_set_prices_tx_fee() {
        let mut env = valid_env();
        env.insert("SET_PRICES_TX_FEE", "0".to_string());

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(matches!(
            &err.0[0],
            EnvError::InvalidVar {
                var: "SET_PRICES_TX_FEE",
                ..
            }
        ));
    }

    #[test]
    fn config_from_lookup_rejects_zero_keeper_tx_fee() {
        let mut env = valid_env();
        env.insert("KEEPER_TX_FEE", "0".to_string());

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(matches!(
            &err.0[0],
            EnvError::InvalidVar {
                var: "KEEPER_TX_FEE",
                ..
            }
        ));
    }

    // ── #1464–#1467: loop bounds, keeper index, pyth key, source headroom ───

    fn invalid_var_names(err: &EnvErrors) -> Vec<&'static str> {
        err.0
            .iter()
            .filter_map(|e| match e {
                EnvError::InvalidVar { var, .. } => Some(*var),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn loop_intervals_outside_bounds_are_rejected() {
        for (var, value) in [
            ("PRICE_LOOP_MS", "1"),
            ("PRICE_LOOP_MS", "249"),
            ("KEEPER_LOOP_MS", "1"),
            ("KEEPER_LOOP_MS", "60001"),
        ] {
            let mut env = valid_env();
            env.insert(var, value.to_string());

            let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();
            assert!(
                invalid_var_names(&err).contains(&var),
                "{var}={value}: {err}"
            );
        }
    }

    #[test]
    fn loop_intervals_at_the_bounds_are_accepted() {
        let mut env = valid_env();
        env.insert("PRICE_LOOP_MS", MIN_LOOP_MS.to_string());
        env.insert("KEEPER_LOOP_MS", MAX_LOOP_MS.to_string());

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();
        assert_eq!(cfg.price_loop_interval, Duration::from_millis(MIN_LOOP_MS));
        assert_eq!(cfg.keeper_loop_interval, Duration::from_millis(MAX_LOOP_MS));
    }

    #[test]
    fn price_loop_not_shorter_than_stale_after_seconds_is_rejected() {
        // config/tokens.json ships stale_after_seconds = 60.
        let mut env = valid_env();
        env.insert("PRICE_LOOP_MS", "60000".to_string());

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();
        assert!(err.to_string().contains("stale_after_seconds"), "{err}");
    }

    #[test]
    fn keeper_index_above_the_cap_is_rejected() {
        let mut env = valid_env();
        env.insert("KEEPER_INDEX", (MAX_KEEPER_INDEX + 1).to_string());
        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();
        assert!(invalid_var_names(&err).contains(&"KEEPER_INDEX"), "{err}");

        env.insert("KEEPER_INDEX", MAX_KEEPER_INDEX.to_string());
        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();
        assert_eq!(cfg.keeper_index, MAX_KEEPER_INDEX);
    }

    #[test]
    fn malformed_pyth_api_key_is_rejected_without_echoing_it() {
        for key in ["short", "abcdefgh ijklmnopqrst"] {
            let mut env = valid_env();
            env.insert("PYTH_API_KEY", key.to_string());

            let err = Config::from_lookup(|k| env.get(k).cloned()).unwrap_err();
            assert!(invalid_var_names(&err).contains(&"PYTH_API_KEY"), "{err}");
            assert!(
                !err.to_string().contains(key),
                "error must not echo the key"
            );
        }
    }

    #[test]
    fn parse_price_feed_config_rejects_staleness_above_contract_window() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["fixed"],"min_sources":1,"fixed_price":"1000000000000000000000000000000","stale_after_seconds":271}]"#;

        let err = parse_price_feed_config(json).unwrap_err();

        assert!(err.to_string().contains("stale_after_seconds"), "{err}");
        assert!(err.to_string().contains("270"), "{err}");
    }

    #[test]
    fn parse_price_feed_config_rejects_zero_stale_after_seconds() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["fixed"],"min_sources":1,"fixed_price":"1000000000000000000000000000000","stale_after_seconds":0}]"#;

        let err = parse_price_feed_config(json).unwrap_err();

        assert!(err.to_string().contains("stale_after_seconds"), "{err}");
    }

    #[test]
    fn parse_price_feed_config_accepts_staleness_at_contract_window_edge() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["fixed"],"min_sources":1,"fixed_price":"1000000000000000000000000000000","stale_after_seconds":270}]"#;

        assert!(parse_price_feed_config(json).is_ok());
    }

    #[test]
    fn validate_staleness_above_loop_interval_uses_whole_seconds() {
        let json = r#"[{"symbol":"TUSDC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["fixed"],"min_sources":1,"fixed_price":"1000000000000000000000000000000","stale_after_seconds":2}]"#;
        let tokens = parse_price_feed_config(json).unwrap().tokens;

        // A 2.5 s refresh outruns a 2 s freshness window.
        assert!(
            validate_staleness_above_loop_interval(&tokens, Duration::from_millis(2_500)).is_err()
        );
        // A 1.5 s refresh leaves headroom between refreshes.
        assert!(
            validate_staleness_above_loop_interval(&tokens, Duration::from_millis(1_500)).is_ok()
        );
    }

    #[test]
    fn config_from_lookup_rejects_staleness_not_above_price_loop() {
        let mut env = valid_env();
        env.insert(
            "PRICE_FEED_CONFIG",
            r#"[{"symbol":"TUSDC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["fixed"],"min_sources":1,"fixed_price":"1000000000000000000000000000000","stale_after_seconds":1}]"#.to_string(),
        );

        let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

        assert!(
            err.0.iter().any(|error| matches!(
                error,
                EnvError::TokenConfig(ConfigError::InvalidToken { .. })
            )),
            "expected a token-config error, got: {err}"
        );
        assert!(err.to_string().contains("PRICE_LOOP_MS"), "{err}");
    }

    // #1463 — a mistyped extra three zeros must fail at boot, naming the limit.
    #[test]
    fn config_from_lookup_rejects_tx_fees_above_the_cap() {
        for var in ["SET_PRICES_TX_FEE", "KEEPER_TX_FEE"] {
            let mut env = valid_env();
            env.insert(var, (MAX_TX_FEE_STROOPS + 1).to_string());

            let err = Config::from_lookup(|key| env.get(key).cloned()).unwrap_err();

            let EnvError::InvalidVar { var: got, reason } = &err.0[0] else {
                panic!("{var}: expected InvalidVar, got {err}");
            };
            assert_eq!(*got, var);
            assert!(reason.contains("10000000"), "{reason}");
        }
    }

    #[test]
    fn well_formed_pyth_api_key_is_accepted() {
        let mut env = valid_env();
        env.insert("PYTH_API_KEY", "0123456789abcdef0123".to_string());

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();
        assert!(cfg.pyth_api_key.is_some());
    }

    #[test]
    fn pyth_tokens_are_reported_only_when_the_key_is_missing() {
        let cfg = parse_price_feed_config(
            r#"[
                {"symbol":"BTC","stellar_address":"CCFTOPHUPSUDO2MB4X5D3XYJ2HRJ7NJPAW4UVPAVN7ZLE63EZLSMXDUO","sources":["binance","pyth"],"binance_symbol":"BTCUSDT","pyth_feed_id":"0xabc","min_sources":1},
                {"symbol":"ETH","stellar_address":"CAJ6BZKGFT47ALGMVFZZGAOXBV2RWIVYVCU4WJCQIURKRNXU346RWVAU","sources":["binance"],"binance_symbol":"ETHUSDT","min_sources":1}
            ]"#,
        )
        .unwrap();

        assert_eq!(pyth_symbols_without_key(&cfg, false), vec!["BTC"]);
        assert!(pyth_symbols_without_key(&cfg, true).is_empty());
    }

    #[test]
    fn outlier_rejection_degrades_with_three_sources_and_min_two() {
        let cfg = load_price_feed_config(None).unwrap();
        let mut token = cfg.tokens[0].clone();

        token.sources = vec!["binance".into(), "coinbase".into(), "pyth".into()];
        token.min_sources = 2;
        assert!(outlier_rejection_can_degrade(&token));

        token.min_sources = 3;
        assert!(!outlier_rejection_can_degrade(&token));

        token.sources.truncate(2);
        token.min_sources = 2;
        assert!(!outlier_rejection_can_degrade(&token));
    }

    #[test]
    fn config_from_lookup_accepts_tx_fees_at_the_cap() {
        let mut env = valid_env();
        env.insert("SET_PRICES_TX_FEE", MAX_TX_FEE_STROOPS.to_string());
        env.insert("KEEPER_TX_FEE", MAX_TX_FEE_STROOPS.to_string());

        let config = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(config.set_prices_tx_fee, MAX_TX_FEE_STROOPS);
        assert_eq!(config.keeper_tx_fee, MAX_TX_FEE_STROOPS);
    }

    #[test]
    fn tx_fee_warning_threshold_is_relative_to_the_default() {
        let (set, keeper) = (DEFAULT_SET_PRICES_TX_FEE, DEFAULT_KEEPER_TX_FEE);

        assert!(!tx_fee_is_unusually_high(set, set));
        assert!(!tx_fee_is_unusually_high(keeper * 2, keeper));
        assert!(tx_fee_is_unusually_high(keeper * 2 + 1, keeper));
        assert!(tx_fee_is_unusually_high(MAX_TX_FEE_STROOPS, set));
    }

    // #1462 — 0 stays accepted for local testing, but is recognised as
    // disabling the gate so boot logs a warning naming it.
    #[test]
    fn zero_min_keeper_balance_is_accepted_and_flagged_as_disabling_the_gate() {
        let mut env = valid_env();
        env.insert("MIN_KEEPER_BALANCE_XLM", "0".to_string());

        let config = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert!(balance_gate_disabled(config.min_keeper_balance_xlm));
        assert!(!balance_gate_disabled(DEFAULT_MIN_KEEPER_BALANCE_XLM));
        assert!(!balance_gate_disabled(0.5));
    }

    // #1569 - boundary values around MAX_TX_FEE_STROOPS.
    #[test]
    fn validate_tx_fee_rejects_zero_accepts_one() {
        assert!(matches!(
            validate_tx_fee("SET_PRICES_TX_FEE", 0),
            Err(EnvError::InvalidVar { .. })
        ));
        assert_eq!(validate_tx_fee("SET_PRICES_TX_FEE", 1).unwrap(), 1);
    }

    #[test]
    fn validate_tx_fee_accepts_max_and_rejects_above_max() {
        assert_eq!(
            validate_tx_fee("KEEPER_TX_FEE", MAX_TX_FEE_STROOPS).unwrap(),
            MAX_TX_FEE_STROOPS
        );
        assert_eq!(
            validate_tx_fee("KEEPER_TX_FEE", MAX_TX_FEE_STROOPS - 1).unwrap(),
            MAX_TX_FEE_STROOPS - 1
        );
        assert!(matches!(
            validate_tx_fee("KEEPER_TX_FEE", MAX_TX_FEE_STROOPS + 1),
            Err(EnvError::InvalidVar { .. })
        ));
    }
}
    #[test]
    fn config_from_lookup_all_optional_env_vars_unset_uses_defaults() {
        let mut env = valid_env();
        for key in [
            "STELLAR_NETWORK",
            "BIND_ADDR",
            "STELLAR_RPC_URL",
            "HORIZON_URL",
            "KEEPER_INDEX",
            "ADMIN_API_TOKEN",
            "PYTH_API_KEY",
            "COINBASE_BASE_URL",
            "BINANCE_BASE_URL",
            "PYTH_HERMES_URL",
            "MIN_KEEPER_BALANCE_XLM",
            "SET_PRICES_TX_FEE",
            "KEEPER_TX_FEE",
            "PRICE_LOOP_MS",
            "KEEPER_LOOP_MS",
        ] {
            env.remove(key);
        }

        let cfg = Config::from_lookup(|key| env.get(key).cloned()).unwrap();

        assert_eq!(cfg.network, Network::Testnet);
        assert_eq!(cfg.bind_addr, DEFAULT_BIND_ADDR.parse().unwrap());
        assert_eq!(cfg.stellar_rpc_url, TESTNET_RPC_URL);
        assert_eq!(cfg.horizon_url, DEFAULT_TESTNET_HORIZON_URL);
        assert_eq!(cfg.keeper_index, 0);
        assert!(cfg.admin_api_token.is_none());
        assert!(cfg.pyth_api_key.is_none());
        assert_eq!(cfg.coinbase_base_url, COINBASE_EXCHANGE_RATES_URL);
        assert_eq!(cfg.binance_base_url, BINANCE_TICKER_PRICE_URL);
        assert_eq!(cfg.pyth_hermes_url, PYTH_HERMES_URL);
        assert_eq!(cfg.min_keeper_balance_xlm, DEFAULT_MIN_KEEPER_BALANCE_XLM);
        assert_eq!(cfg.set_prices_tx_fee, DEFAULT_SET_PRICES_TX_FEE);
        assert_eq!(cfg.keeper_tx_fee, DEFAULT_KEEPER_TX_FEE);
        assert_eq!(
            cfg.price_loop_interval,
            Duration::from_millis(DEFAULT_PRICE_LOOP_MS)
        );
        assert_eq!(
            cfg.keeper_loop_interval,
            Duration::from_millis(DEFAULT_KEEPER_LOOP_MS)
        );
    }
}
