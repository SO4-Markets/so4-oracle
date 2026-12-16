//! #1558 — integration test for the full price-cycle-to-submission pipeline.
//!
//! Runs `run_price_cycle` (prices land in the cache) then `run_keeper_cycle`
//! (prices are submitted on-chain), asserting the handoff between the two.

use std::sync::Arc;

use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

mod common;

use common::{fixed_token, test_config_with_tokens};
use oracle::price_loop::run_price_cycle;
use oracle::state::AppState;

const TUSDC_KEY: &str = "tusdc";

fn test_token() -> shared_config::TokenConfig {
    fixed_token("TUSDC", "GDIEVMRSOQV3JKZ2CNUL2RQV4TTNAISKW4NAC25PQUQKGMWJO6DTOAE7")
}

fn ledger_ok() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": { "id": "abc", "sequence": 12345, "protocolVersion": "22" }
    })
}

/// Mock RPC that answers the full keeper-cycle surface: getLatestLedger,
/// getLedgerEntries (account sequence), simulateTransaction (no pending work),
/// sendTransaction (PENDING), getTransaction (SUCCESS).
fn mount_full_pipeline(mock: &MockServer) -> impl Fn(&Request) -> ResponseTemplate {
    let _ = mock;
    |req: &Request| {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let method = body["method"].as_str().unwrap_or("");
        match method {
            "getLatestLedger" => {
                ResponseTemplate::new(200).set_body_json(ledger_ok())
            }
            "getLedgerEntries" => {
                ResponseTemplate::new(200).set_body_json(common::account_entry_response(100))
            }
            "simulateTransaction" => {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "result": 0
                }))
            }
            "sendTransaction" => {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1,
                    "result": {
                        "status": "PENDING",
                        "hash": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                    }
                }))
            }
            "getTransaction" => {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1,
                    "result": {
                        "status": "SUCCESS",
                        "ledger": 50001,
                        "diagnosticEventsXdr": []
                    }
                }))
            }
            _ => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0", "id": 1,
                "error": {"code": -1, "message": "unknown method"}
            })),
        }
    }
}

#[tokio::test]
async fn price_cycle_then_keeper_cycle_submits_cached_price() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(mount_full_pipeline(&mock_server))
        .mount(&mock_server)
        .await;

    let config = test_config_with_tokens(
        &mock_server.uri(),
        "http://127.0.0.1:9",
        vec![test_token()],
    );
    let state = Arc::new(AppState::new(config));

    // Phase 1: price cycle fetches and caches the price.
    run_price_cycle(Arc::clone(&state)).await;

    {
        let cache = state.price_cache.read().await;
        let cached = cache
            .prices
            .get(TUSDC_KEY)
            .expect("price cycle must populate the cache");
        assert!(cached.min > 0, "cached min must be positive");
        assert!(cached.max > 0, "cached max must be positive");
        assert!(
            cache.last_updated.is_some(),
            "last_updated must be set after a successful price cycle"
        );
    }

    // Phase 2: keeper cycle consumes the cached price and submits on-chain.
    let summary = oracle::keeper_loop::run_keeper_cycle(Arc::clone(&state))
        .await
        .expect("keeper cycle must succeed after a successful price cycle");

    assert_eq!(summary.errors, 0, "pipeline must not record errors");
    assert!(
        !summary.prices_stale,
        "price from the preceding cycle must count as fresh"
    );

    // At least one sendTransaction must have been issued (set_prices).
    let requests = mock_server.received_requests().await.unwrap_or_default();
    let submitted = requests.iter().any(|req| {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
        body["method"] == "sendTransaction"
    });
    assert!(
        submitted,
        "keeper cycle must submit a transaction after the price cycle populated the cache"
    );
}

#[tokio::test]
async fn price_cycle_failure_leaves_no_price_for_submission() {
    let mock_server = MockServer::start().await;
    // Ledger fetch fails → price cycle aborts before any token is cached.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "error": {"code": -32000, "message": "node unavailable"}
        })))
        .mount(&mock_server)
        .await;

    let config = test_config_with_tokens(
        &mock_server.uri(),
        "http://127.0.0.1:9",
        vec![test_token()],
    );
    let state = Arc::new(AppState::new(config));

    run_price_cycle(Arc::clone(&state)).await;

    {
        let cache = state.price_cache.read().await;
        assert!(
            cache.prices.is_empty(),
            "a failed price cycle must leave the cache empty"
        );
    }

    // Without a cached price the keeper cycle must not submit.
    let summary = oracle::keeper_loop::run_keeper_cycle(Arc::clone(&state))
        .await
        .expect("keeper cycle must degrade gracefully with no prices");

    assert!(summary.prices_stale, "no cached price means prices_stale");
    let requests = mock_server.received_requests().await.unwrap_or_default();
    let submitted = requests.iter().any(|req| {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
        body["method"] == "sendTransaction"
    });
    assert!(
        !submitted,
        "no transaction may be submitted without a cached price"
    );
}
