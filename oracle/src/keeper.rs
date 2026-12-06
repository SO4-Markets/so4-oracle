use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::stellar_rpc::{get_account_balance, RpcError};

/// 1 XLM expressed in stroops.
pub const XLM_IN_STROOPS: i64 = 10_000_000;

/// Stellar's base reserve per ledger entry, in stroops: 0.5 XLM (#1446).
///
/// This is the network's `baseReserve` ledger-header parameter. It is not a
/// protocol constant — it can change by validator vote — but it has been
/// 0.5 XLM since protocol 10, so it is kept as a named constant here rather
/// than fetched on every balance check.
pub const BASE_RESERVE_PER_ENTRY_STROOPS: i64 = 5_000_000;

/// Default minimum keeper balance: 10 XLM.
pub const DEFAULT_MIN_KEEPER_BALANCE_XLM: f64 = 10.0;

pub struct KeeperBalanceConfig {
    pub horizon_url: String,
    pub account_id: String,
    /// Minimum acceptable spendable balance in XLM.
    pub min_balance_xlm: f64,
}

impl KeeperBalanceConfig {
    /// The minimum as exact stroops, so the threshold check is an integer
    /// comparison rather than a float one (#1445).
    pub fn min_balance_stroops(&self) -> i64 {
        xlm_to_stroops(self.min_balance_xlm)
    }
}

/// Converts an XLM amount (as configured) to the nearest whole stroop.
pub fn xlm_to_stroops(xlm: f64) -> i64 {
    (xlm * XLM_IN_STROOPS as f64).round() as i64
}

/// Converts stroops to XLM. Only for display and JSON output — every
/// decision is made on stroops (#1445).
pub fn stroops_to_xlm(stroops: i64) -> f64 {
    stroops as f64 / XLM_IN_STROOPS as f64
}

/// The account's locked minimum balance: `(2 + subentries) × base reserve`
/// (#1446). Every trustline, offer, data entry or extra signer on the keeper
/// account is a subentry and raises it.
pub fn reserve_stroops(subentry_count: u32) -> i64 {
    (2 + i64::from(subentry_count)) * BASE_RESERVE_PER_ENTRY_STROOPS
}

/// Spendable balance once the locked reserve is subtracted (#1215). The one
/// place this arithmetic lives (#1447).
pub fn spendable_stroops(total_stroops: i64, subentry_count: u32) -> i64 {
    total_stroops.saturating_sub(reserve_stroops(subentry_count))
}

/// The keeper's balance: the on-chain total and the part of it that is
/// actually spendable once the account reserve is locked away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeeperBalance {
    pub total_stroops: i64,
    pub spendable_stroops: i64,
}

/// Check the keeper balance against the configured minimum.
///
/// Logs `error!` only on the transition into the low-balance state (and
/// `info!` on recovery). Subsequent checks while the balance remains low
/// use `debug!` so readiness probes do not flood logs.
///
/// The `below_min` flag is scoped to the application instance rather than
/// a bare process-global, so concurrent callers (e.g. /ready and
/// /keeper/balance) share well-defined state (#737).
pub async fn check_keeper_balance(
    cfg: &KeeperBalanceConfig,
    below_min: &Arc<AtomicBool>,
) -> Result<KeeperBalance, RpcError> {
    let account = get_account_balance(&cfg.horizon_url, &cfg.account_id).await?;
    let balance = KeeperBalance {
        total_stroops: account.balance_stroops,
        spendable_stroops: spendable_stroops(account.balance_stroops, account.subentry_count),
    };
    let spendable_xlm = stroops_to_xlm(balance.spendable_stroops);

    if balance.spendable_stroops < cfg.min_balance_stroops() {
        let was_below = below_min.swap(true, Ordering::Relaxed);
        if was_below {
            tracing::debug!(
                event = "keeper_balance_still_low",
                balance_xlm = spendable_xlm,
                min_balance_xlm = cfg.min_balance_xlm,
                account_id = cfg.account_id,
                "keeper balance still below minimum"
            );
        } else {
            tracing::error!(
                event = "keeper_balance_low",
                balance_xlm = spendable_xlm,
                min_balance_xlm = cfg.min_balance_xlm,
                account_id = cfg.account_id,
                "keeper balance below minimum"
            );
        }
        return Err(RpcError::BalanceBelowMinimum {
            balance_stroops: balance.total_stroops,
            balance_xlm: spendable_xlm,
            min_xlm: cfg.min_balance_xlm,
        });
    }

    if below_min.swap(false, Ordering::Relaxed) {
        tracing::info!(
            event = "keeper_balance_recovered",
            balance_xlm = spendable_xlm,
            min_balance_xlm = cfg.min_balance_xlm,
            "keeper balance recovered above minimum"
        );
    } else {
        tracing::debug!(
            balance_xlm = spendable_xlm,
            min_balance_xlm = cfg.min_balance_xlm,
            "keeper balance ok"
        );
    }

    Ok(balance)
}

/// JSON-serialisable balance response for the HTTP endpoint.
#[derive(serde::Serialize)]
pub struct BalanceResponse {
    pub account_id: String,
    pub balance_stroops: i64,
    pub balance_xlm: f64,
    pub below_minimum: bool,
    pub min_balance_xlm: f64,
}

pub fn build_balance_response(
    cfg: &KeeperBalanceConfig,
    balance: KeeperBalance,
) -> BalanceResponse {
    BalanceResponse {
        account_id: cfg.account_id.clone(),
        balance_stroops: balance.total_stroops,
        balance_xlm: stroops_to_xlm(balance.spendable_stroops),
        below_minimum: balance.spendable_stroops < cfg.min_balance_stroops(),
        min_balance_xlm: cfg.min_balance_xlm,
    }
}

/// Testnet Friendbot URL base (Issue #120, #1172).
pub const FRIENDBOT_URL: &str = "https://friendbot.stellar.org";

/// Call the Stellar testnet Friendbot to fund `account_id`.
pub async fn fund_keeper_via_friendbot(account_id: &str) -> Result<(), String> {
    fund_keeper_at(FRIENDBOT_URL, account_id).await
}

/// Call Friendbot at `base_url` to fund `account_id`.
pub async fn fund_keeper_at(base_url: &str, account_id: &str) -> Result<(), String> {
    let url = format!("{base_url}?addr={account_id}");
    tracing::info!(account_id, "calling Friendbot");

    let response = crate::http::client()
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Friendbot fetch failed: {e}"))?;

    let status = response.status().as_u16();
    if status == 200 {
        tracing::info!(
            account_id,
            status,
            "Friendbot response accepted (newly funded)"
        );
        return Ok(());
    }

    let body = response
        .text()
        .await
        .unwrap_or_else(|_| "(unreadable body)".to_string());

    if status == 400 && body.contains("createAccountAlreadyExist") {
        tracing::info!(
            account_id,
            status,
            "Friendbot response accepted (already funded)"
        );
        return Ok(());
    }

    Err(format!(
        "Friendbot returned {status} for {account_id}: {body}"
    ))
}

/// Checks keeper balance on testnet startup and auto-funds via Friendbot
/// if the balance is below the configured minimum (#1172).
pub async fn fund_keeper_on_testnet_startup_with_url(
    cfg: &KeeperBalanceConfig,
    is_testnet: bool,
    below_min: &Arc<AtomicBool>,
    friendbot_url: &str,
) -> Result<bool, String> {
    if !is_testnet {
        return Ok(false);
    }

    match check_keeper_balance(cfg, below_min).await {
        Ok(_) => {
            tracing::info!(
                account_id = cfg.account_id,
                "testnet keeper balance is above minimum"
            );
            Ok(false)
        }
        Err(RpcError::BalanceBelowMinimum {
            balance_xlm,
            min_xlm,
            ..
        }) => {
            tracing::warn!(
                account_id = cfg.account_id,
                balance_xlm,
                min_balance_xlm = min_xlm,
                "testnet keeper balance below minimum at startup; attempting Friendbot auto-funding"
            );
            fund_keeper_at(friendbot_url, &cfg.account_id).await?;
            if let Ok(new_stroops) = check_keeper_balance(cfg, below_min).await {
                let new_xlm = new_stroops as f64 / XLM_IN_STROOPS as f64;
                tracing::info!(
                    account_id = cfg.account_id,
                    balance_xlm = new_xlm,
                    "testnet keeper balance recovered after Friendbot funding"
                );
            }
            Ok(true)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                account_id = cfg.account_id,
                "unable to check testnet keeper balance at startup; proceeding"
            );
            Ok(false)
        }
    }
}

/// Check keeper balance at testnet startup and auto-fund via default Friendbot
/// if below minimum (#1172).
pub async fn fund_keeper_on_testnet_startup(
    cfg: &KeeperBalanceConfig,
    is_testnet: bool,
    below_min: &Arc<AtomicBool>,
) -> Result<bool, String> {
    fund_keeper_on_testnet_startup_with_url(cfg, is_testnet, below_min, FRIENDBOT_URL).await
}

/// Alias for [`fund_keeper_on_testnet_startup`] (#1172).
pub async fn auto_fund_testnet_keeper_at_startup(
    cfg: &KeeperBalanceConfig,
    is_testnet: bool,
    below_min: &Arc<AtomicBool>,
) -> Result<bool, String> {
    fund_keeper_on_testnet_startup(cfg, is_testnet, below_min).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stellar_rpc::parse_account_balance_response;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn low_balance_body() -> &'static str {
        r#"{"id":"GABC","balances":[{"asset_type":"native","balance":"3.0000000"}]}"#
    }

    #[test]
    fn parse_low_balance_from_mocked_rpc() {
        let stroops = parse_account_balance_response(low_balance_body()).unwrap();
        assert_eq!(stroops, 30_000_000); // 3 XLM in stroops
    }

    fn cfg(min_balance_xlm: f64) -> KeeperBalanceConfig {
        KeeperBalanceConfig {
            horizon_url: "https://horizon-testnet.stellar.org".to_string(),
            account_id: "GABC".to_string(),
            min_balance_xlm,
        }
    }

    fn balance(total_stroops: i64, subentry_count: u32) -> KeeperBalance {
        KeeperBalance {
            total_stroops,
            spendable_stroops: spendable_stroops(total_stroops, subentry_count),
        }
    }

    #[test]
    fn below_minimum_detected() {
        let resp = build_balance_response(&cfg(10.0), balance(30_000_000, 0)); // 3 XLM
        assert!(resp.below_minimum);
        assert_eq!(resp.balance_stroops, 30_000_000);
        // Spendable: 3 XLM minus the 1 XLM reserve of an account with no subentries.
        assert_eq!(resp.balance_xlm, 2.0);
    }

    #[test]
    fn above_minimum_not_flagged() {
        let resp = build_balance_response(&cfg(10.0), balance(200_000_000, 0)); // 20 XLM
        assert!(!resp.below_minimum);
        assert_eq!(resp.balance_xlm, 19.0);
    }

    // #1446 — the reserve is (2 + subentries) × 0.5 XLM, not a fixed 1 XLM.
    #[test]
    fn reserve_grows_with_subentries() {
        assert_eq!(reserve_stroops(0), 10_000_000);
        assert_eq!(reserve_stroops(1), 15_000_000);
        assert_eq!(reserve_stroops(4), 30_000_000);
        assert_eq!(spendable_stroops(100_000_000, 1), 85_000_000);
    }

    // #1445 — the threshold is an exact integer comparison: spendable equal to
    // the minimum is not below it, one stroop less is.
    #[test]
    fn minimum_boundary_is_exact_in_stroops() {
        let reserve = reserve_stroops(0);
        let at_min = build_balance_response(&cfg(10.0), balance(100_000_000 + reserve, 0));
        assert!(!at_min.below_minimum);
        let one_short = build_balance_response(&cfg(10.0), balance(99_999_999 + reserve, 0));
        assert!(one_short.below_minimum);
    }

    #[test]
    fn xlm_and_stroops_convert_exactly_for_configured_values() {
        assert_eq!(xlm_to_stroops(10.0), 100_000_000);
        assert_eq!(xlm_to_stroops(0.1), 1_000_000);
        assert_eq!(xlm_to_stroops(0.0000001), 1);
        assert_eq!(stroops_to_xlm(25_000_000), 2.5);
    }

    // ── check_keeper_balance — HTTP-level tests (#406) ────────────────────────

    /// Closes #414: above minimum returns Ok(stroops).
    #[tokio::test]
    async fn check_keeper_balance_above_minimum_returns_ok() {
        use wiremock::matchers::path;

        let server = MockServer::start().await;
        let body = r#"{
            "id": "GKEEPER",
            "balances": [{"asset_type":"native","balance":"20.0000000"}]
        }"#;

        Mock::given(method("GET"))
            .and(path("/accounts/GKEEPER"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let cfg = KeeperBalanceConfig {
            horizon_url: server.uri(),
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };

        let below_min = Arc::new(AtomicBool::new(false));
        let balance = check_keeper_balance(&cfg, &below_min).await.unwrap();
        assert_eq!(balance.total_stroops, 200_000_000); // 20 XLM in stroops
        assert_eq!(balance.spendable_stroops, 190_000_000);
    }

    // #1446 — the subentry count from Horizon's account response raises the
    // reserve, so a keeper with subentries has less spendable balance.
    #[tokio::test]
    async fn check_keeper_balance_uses_horizon_subentry_count() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "subentry_count": 3,
                "balances": [{"asset_type": "native", "balance": "12.0000000"}]
            })))
            .mount(&server)
            .await;

        let cfg = KeeperBalanceConfig {
            horizon_url: server.uri(),
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };

        // 12 XLM total − (2 + 3) × 0.5 XLM reserve = 9.5 XLM spendable < 10.
        let below_min = Arc::new(AtomicBool::new(false));
        let err = check_keeper_balance(&cfg, &below_min).await.unwrap_err();
        assert!(matches!(
            err,
            RpcError::BalanceBelowMinimum {
                balance_stroops: 120_000_000,
                ..
            }
        ));
    }

    /// Closes #413: below minimum returns Err(BalanceBelowMinimum).
    #[tokio::test]
    async fn check_keeper_balance_below_minimum_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "balances": [{"asset_type": "native", "balance": "3.0000000"}]
            })))
            .mount(&server)
            .await;

        let cfg = KeeperBalanceConfig {
            horizon_url: server.uri(),
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };

        let below_min = Arc::new(AtomicBool::new(false));
        let err = check_keeper_balance(&cfg, &below_min).await.unwrap_err();
        assert!(matches!(err, RpcError::BalanceBelowMinimum { .. }));
    }

    /// Horizon unreachable returns NetworkError.
    #[tokio::test]
    async fn check_keeper_balance_horizon_unreachable_returns_network_error() {
        let cfg = KeeperBalanceConfig {
            horizon_url: "http://127.0.0.1:19999".to_string(), // nothing listening
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };

        let below_min = Arc::new(AtomicBool::new(false));
        let err = check_keeper_balance(&cfg, &below_min).await.unwrap_err();
        assert!(matches!(err, RpcError::NetworkError(_)));
    }

    // ── fund_keeper_via_friendbot — HTTP-level tests ─────────────────────────

    /// Verifies that a 400 response from Friendbot (account already funded) is
    /// treated as success — the operation is idempotent.
    #[tokio::test]
    async fn fund_keeper_via_friendbot_already_funded_400_returns_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(400).set_body_string(
                    r#"{"detail":"createAccountAlreadyExist","status":400,"title":"Transaction Failed"}"#,
                ),
            )
            .mount(&server)
            .await;

        let result = super::fund_keeper_at(&server.uri(), "GNEWACCOUNT").await;
        assert!(result.is_ok());
    }

    /// Verifies that a 200 response from Friendbot (new account funded) returns Ok.
    #[tokio::test]
    async fn fund_keeper_via_friendbot_new_account_200_returns_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"hash":"abc123","ledger":12345}"#),
            )
            .mount(&server)
            .await;

        let result = super::fund_keeper_at(&server.uri(), "GNEWACCOUNT").await;
        assert!(result.is_ok());
    }

    /// Verifies that an unrelated 400 response from Friendbot is treated as an error.
    #[tokio::test]
    async fn fund_keeper_via_friendbot_unrelated_400_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"detail":"invalid_field","status":400,"title":"Transaction Failed"}"#,
            ))
            .mount(&server)
            .await;

        let result = super::fund_keeper_at(&server.uri(), "GNEWACCOUNT").await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err();
        assert!(err_msg.contains("Friendbot returned 400"));
        assert!(err_msg.contains("invalid_field"));
    }

    /// Verifies that a non-200/400 response (e.g. 500) returns an error
    /// containing both the status code and the response body.
    /// Closes #526.
    #[tokio::test]
    async fn fund_keeper_via_friendbot_500_returns_error_with_status_and_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(500).set_body_string(r#"{"detail":"internal server error"}"#),
            )
            .mount(&server)
            .await;

        let err = super::fund_keeper_at(&server.uri(), "GKEEPER")
            .await
            .unwrap_err();

        assert!(
            err.contains("500"),
            "error should contain status code, got: {err}"
        );
        assert!(
            err.contains("internal server error"),
            "error should contain response body, got: {err}"
        );
    }

    /// Verifies that a 429 (rate-limited) response surfaces the body for debugging.
    /// Closes #526.
    #[tokio::test]
    async fn fund_keeper_via_friendbot_429_returns_error_with_status_and_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).set_body_string(r#"{"error":"rate limited"}"#))
            .mount(&server)
            .await;

        let err = super::fund_keeper_at(&server.uri(), "GKEEPER")
            .await
            .unwrap_err();

        assert!(
            err.contains("429"),
            "error should contain status code, got: {err}"
        );
        assert!(
            err.contains("rate limited"),
            "error should contain response body, got: {err}"
        );
    }

    // ── fund_keeper_on_testnet_startup tests (#1172) ───────────────────

    #[tokio::test]
    async fn fund_keeper_on_testnet_startup_skips_when_not_testnet() {
        let cfg = KeeperBalanceConfig {
            horizon_url: "http://127.0.0.1:19999".to_string(),
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };
        let below_min = Arc::new(AtomicBool::new(false));
        let funded = super::fund_keeper_on_testnet_startup_with_url(
            &cfg,
            false,
            &below_min,
            "http://127.0.0.1:19999",
        )
        .await
        .unwrap();

        assert!(!funded);
    }

    #[tokio::test]
    async fn fund_keeper_on_testnet_startup_skips_when_balance_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "balances": [{"asset_type": "native", "balance": "20.0000000"}]
            })))
            .mount(&server)
            .await;

        let cfg = KeeperBalanceConfig {
            horizon_url: server.uri(),
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };
        let below_min = Arc::new(AtomicBool::new(false));
        let funded =
            super::fund_keeper_on_testnet_startup_with_url(&cfg, true, &below_min, &server.uri())
                .await
                .unwrap();

        assert!(!funded);
        assert!(!below_min.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn fund_keeper_on_testnet_startup_funds_when_below_minimum() {
        use wiremock::matchers::query_param;

        let server = MockServer::start().await;
        // First Horizon balance check returns 3 XLM (below min)
        // Second Horizon balance check (after funding) returns 20 XLM (above min)
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/accounts/GKEEPER"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "balances": [{"asset_type": "native", "balance": "3.0000000"}]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/accounts/GKEEPER"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "balances": [{"asset_type": "native", "balance": "20.0000000"}]
            })))
            .mount(&server)
            .await;

        // Friendbot endpoint
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/friendbot"))
            .and(query_param("addr", "GKEEPER"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"hash":"123"}"#))
            .mount(&server)
            .await;

        let cfg = KeeperBalanceConfig {
            horizon_url: server.uri(),
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };
        let below_min = Arc::new(AtomicBool::new(false));
        let friendbot_url = format!("{}/friendbot", server.uri());
        let funded =
            super::fund_keeper_on_testnet_startup_with_url(&cfg, true, &below_min, &friendbot_url)
                .await
                .unwrap();

        assert!(funded);
        assert!(!below_min.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn fund_keeper_on_testnet_startup_handles_horizon_error_gracefully() {
        let cfg = KeeperBalanceConfig {
            horizon_url: "http://127.0.0.1:19999".to_string(), // unreachable
            account_id: "GKEEPER".to_string(),
            min_balance_xlm: 10.0,
        };
        let below_min = Arc::new(AtomicBool::new(false));
        let funded = super::fund_keeper_on_testnet_startup_with_url(
            &cfg,
            true,
            &below_min,
            "http://127.0.0.1:19999",
        )
        .await
        .unwrap();

        assert!(!funded);
    }
}
