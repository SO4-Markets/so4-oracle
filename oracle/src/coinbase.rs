use serde::Deserialize;

pub const COINBASE_EXCHANGE_RATES_URL: &str =
    "https://api.coinbase.com/v2/exchange-rates?currency=";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoinbasePriceError {
    NetworkError(String),
    HttpError { status: u16, body: String },
    JsonError(String),
    PriceParseError(String),
    MissingUsdRate,
    CurrencyMismatch { expected: String, got: String },
}

impl std::fmt::Display for CoinbasePriceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NetworkError(error) => write!(f, "Coinbase network error: {error}"),
            Self::HttpError { status, body } => {
                if body.is_empty() {
                    write!(f, "Coinbase returned HTTP {status}")
                } else {
                    write!(f, "Coinbase returned HTTP {status}: {body}")
                }
            }
            Self::JsonError(error) => write!(f, "invalid Coinbase response: {error}"),
            Self::PriceParseError(error) => write!(f, "invalid Coinbase price: {error}"),
            Self::MissingUsdRate => f.write_str("Coinbase response has no USD rate"),
            Self::CurrencyMismatch { expected, got } => {
                write!(
                    f,
                    "Coinbase currency mismatch: expected '{}', got '{}'",
                    expected, got
                )
            }
        }
    }
}

impl std::error::Error for CoinbasePriceError {}

impl crate::retry::Retryable for CoinbasePriceError {
    fn is_retryable(&self) -> bool {
        match self {
            // Network errors and transient HTTP statuses (408/425/429/5xx)
            // are retried. Coinbase rate-limits aggressively with 429 (#708);
            // the status table is shared with every other source via
            // is_transient_http_status (#1448).
            Self::NetworkError(_) => true,
            Self::HttpError { status, .. } => crate::retry::is_transient_http_status(*status),
            // Parse/JSON/config errors are permanent failures
            Self::JsonError(_) | Self::PriceParseError(_) | Self::MissingUsdRate => false,
            // Currency mismatch should not be retried - it's a data integrity issue
            Self::CurrencyMismatch { .. } => false,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct CoinbaseResponse {
    pub data: CoinbaseResponseData,
}

#[derive(Debug, Deserialize)]
pub struct CoinbaseResponseData {
    pub currency: String,
    pub rates: std::collections::HashMap<String, String>,
}

pub fn parse_coinbase_response_body(
    body: &str,
    expected_currency: &str,
) -> Result<i128, CoinbasePriceError> {
    let resp: CoinbaseResponse =
        serde_json::from_str(body).map_err(|err| CoinbasePriceError::JsonError(err.to_string()))?;

    // Validate that the returned currency matches what we requested
    if resp.data.currency.to_uppercase() != expected_currency.to_uppercase() {
        return Err(CoinbasePriceError::CurrencyMismatch {
            expected: expected_currency.to_string(),
            got: resp.data.currency,
        });
    }

    let usd_price_str = resp
        .data
        .rates
        .get("USD")
        .ok_or(CoinbasePriceError::MissingUsdRate)?;

    // We reuse the precision parsing from binance, remapping its error.
    // `parse_price_to_precision` is a pure parser: every one of its error
    // paths returns `BinancePriceError::PriceParseError`. The network/HTTP/JSON
    // variants only ever come from binance's HTTP-fetch functions, which this
    // module never calls — so the catch-all arm below is unreachable and only
    // exists to keep the match exhaustive. `debug_assert` makes it loud if
    // that contract is ever widened without updating this call site (#704).
    crate::binance::parse_price_to_precision(usd_price_str).map_err(|err| match err {
        crate::binance::BinancePriceError::PriceParseError(msg) => {
            CoinbasePriceError::PriceParseError(msg)
        }
        other => {
            debug_assert!(
                false,
                "binance::parse_price_to_precision returned a non-parse error: {other:?} — \
                 its error contract widened; update this remap",
            );
            CoinbasePriceError::PriceParseError(format!("unexpected parse error: {other:?}"))
        }
    })
}

pub fn parse_coinbase_http_response(
    status_code: u16,
    body: &str,
    expected_currency: &str,
) -> Result<i128, CoinbasePriceError> {
    if status_code != 200 {
        return Err(CoinbasePriceError::HttpError {
            status: status_code,
            body: crate::http::truncate_error_body(body),
        });
    }
    parse_coinbase_response_body(body, expected_currency)
}

pub fn parse_coinbase_http_result(
    response: Result<(u16, String), String>,
    expected_currency: &str,
) -> Result<i128, CoinbasePriceError> {
    let (status_code, body) = response.map_err(CoinbasePriceError::NetworkError)?;
    parse_coinbase_http_response(status_code, &body, expected_currency)
}

/// Fetch a spot price from the caller-supplied Coinbase base URL.
///
/// There is deliberately no parameterless variant: the price loop always
/// passes `Config::coinbase_base_url`, so tests can point a real `AppState` at
/// a mock server instead of silently reaching production (#1264).
/// Fetches a spot price from the configured Coinbase base URL.
///
/// Callers pass `Config::coinbase_base_url` (production constant by default,
/// overridable with `COINBASE_BASE_URL` for tests) — the fetch path never uses
/// the production constant directly (#1264).
pub async fn fetch_spot_price(base_url: &str, symbol: &str) -> Result<i128, CoinbasePriceError> {
    fetch_spot_price_with_url(base_url, symbol).await
}

pub(crate) async fn fetch_spot_price_with_url(
    base_url: &str,
    symbol: &str,
) -> Result<i128, CoinbasePriceError> {
    // Usually the symbol passed is something like "BTC".
    // If it comes with USDT/USD suffix, strip it to get the base asset.
    // Guard against stripping leaving an empty string (e.g. symbol "USDT"
    // or "USD" exactly) — fall back to the original symbol in that case.
    let base_currency = symbol
        .strip_suffix("USDT")
        .or_else(|| symbol.strip_suffix("USD"))
        .filter(|stripped| !stripped.is_empty())
        .unwrap_or(symbol);

    // The request shape is fixed: the currency is always a query parameter.
    // A caller may still hand us a base URL ending in `?currency=` (the
    // production constant does), so strip that suffix rather than sniffing
    // for magic substrings to decide between query and path-append. A plain
    // `http://host/path` base URL therefore produces `…/path?currency=BTC`
    // too, and a future Coinbase path change cannot silently flip the shape
    // of the request (#1264).
    let clean_url = base_url
        .trim_end_matches("?currency=")
        .trim_end_matches("&currency=");

    let response = crate::http::with_correlation(
        crate::http::client()
            .get(clean_url)
            .query(&[("currency", base_currency)]),
    )
    .send()
    .await
    .map_err(|err| CoinbasePriceError::NetworkError(err.to_string()))?;

    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .map_err(|err| CoinbasePriceError::NetworkError(err.to_string()))?;

    parse_coinbase_http_result(Ok((status, body)), base_currency)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binance::FLOAT_PRECISION;
    use crate::retry::Retryable;

    // #1449 — every variant is classified on purpose. `variant` has no
    // wildcard arm, so a new variant fails to compile until it is listed, and
    // the coverage check fails until it has a case.
    #[test]
    fn every_variant_is_classified() {
        fn variant(err: &CoinbasePriceError) -> &'static str {
            match err {
                CoinbasePriceError::NetworkError(_) => "NetworkError",
                CoinbasePriceError::HttpError { .. } => "HttpError",
                CoinbasePriceError::JsonError(_) => "JsonError",
                CoinbasePriceError::PriceParseError(_) => "PriceParseError",
                CoinbasePriceError::MissingUsdRate => "MissingUsdRate",
                CoinbasePriceError::CurrencyMismatch { .. } => "CurrencyMismatch",
            }
        }
        let http = |status| CoinbasePriceError::HttpError {
            status,
            body: String::new(),
        };
        let mismatch = CoinbasePriceError::CurrencyMismatch {
            expected: "BTC".into(),
            got: "ETH".into(),
        };
        let cases = [
            (CoinbasePriceError::NetworkError("x".into()), true),
            (http(429), true),
            (http(503), true),
            (http(404), false),
            (CoinbasePriceError::JsonError("x".into()), false),
            (CoinbasePriceError::PriceParseError("x".into()), false),
            (CoinbasePriceError::MissingUsdRate, false),
            (mismatch, false),
        ];
        let seen: std::collections::HashSet<_> = cases.iter().map(|(e, _)| variant(e)).collect();
        assert_eq!(seen.len(), 6);
        for (err, expected) in &cases {
            assert_eq!(err.is_retryable(), *expected, "{err:?}");
        }
    }

    // #708 — a 429 from Coinbase means "slow down", not "give up". It must be
    // retried with backoff instead of being classified as a permanent failure.
    #[test]
    fn http_error_429_is_retryable() {
        let err = CoinbasePriceError::HttpError {
            status: 429,
            body: "rate limit exceeded".to_string(),
        };
        assert!(err.is_retryable());
    }

    #[test]
    fn http_error_5xx_is_retryable_and_4xx_is_not() {
        for status in [500, 502, 503] {
            let err = CoinbasePriceError::HttpError {
                status,
                body: String::new(),
            };
            assert!(err.is_retryable(), "status {status} should be retryable");
        }
        for status in [400, 401, 404] {
            let err = CoinbasePriceError::HttpError {
                status,
                body: String::new(),
            };
            assert!(
                !err.is_retryable(),
                "status {status} should not be retryable"
            );
        }
    }

    #[test]
    fn test_parse_coinbase_response_body_success() {
        let body = r#"{
            "data": {
                "currency": "BTC",
                "rates": {
                    "USD": "60000.50",
                    "EUR": "50000.00"
                }
            }
        }"#;

        let parsed = parse_coinbase_response_body(body, "BTC").unwrap();
        assert_eq!(parsed, 60000 * FLOAT_PRECISION + (FLOAT_PRECISION / 2));
    }

    #[test]
    fn test_parse_coinbase_response_body_missing_usd() {
        let body = r#"{
            "data": {
                "currency": "BTC",
                "rates": {
                    "EUR": "50000.00"
                }
            }
        }"#;

        let err = parse_coinbase_response_body(body, "BTC").unwrap_err();
        assert_eq!(err, CoinbasePriceError::MissingUsdRate);
    }

    #[test]
    fn test_parse_coinbase_response_body_currency_mismatch() {
        let body = r#"{
            "data": {
                "currency": "ETH",
                "rates": {
                    "USD": "50000.00"
                }
            }
        }"#;

        let err = parse_coinbase_response_body(body, "BTC").unwrap_err();
        assert!(matches!(
            err,
            CoinbasePriceError::CurrencyMismatch { expected, got }
            if expected == "BTC" && got == "ETH"
        ));
    }

    // #604 — Coinbase reuses binance::parse_price_to_precision, so a "USD" rate
    // of exactly zero must surface as a parse error, not a valid price of 0.
    #[test]
    fn test_parse_coinbase_response_body_rejects_zero_usd_rate() {
        let body = r#"{
            "data": {
                "currency": "BTC",
                "rates": {
                    "USD": "0"
                }
            }
        }"#;

        let err = parse_coinbase_response_body(body, "BTC").unwrap_err();
        assert!(matches!(err, CoinbasePriceError::PriceParseError(_)));
    }

    #[test]
    fn test_parse_coinbase_response_body_invalid_json() {
        let err = parse_coinbase_response_body("not json", "BTC").unwrap_err();
        assert!(matches!(err, CoinbasePriceError::JsonError(_)));
    }

    #[test]
    fn test_parse_coinbase_http_response_non_200() {
        let err = parse_coinbase_http_response(404, "{}", "BTC").unwrap_err();
        assert!(matches!(
            err,
            CoinbasePriceError::HttpError { status: 404, .. }
        ));
    }

    #[test]
    fn test_parse_coinbase_http_result_network_failure() {
        let err = parse_coinbase_http_result(Err("timeout".to_string()), "BTC").unwrap_err();
        assert_eq!(err, CoinbasePriceError::NetworkError("timeout".to_string()));
    }

    // ── #347 acceptance criteria ──────────────────────────────────────────────

    /// #347 / #794 — a raw "SOLUSDT" symbol must be stripped to "SOL" *before*
    /// the Coinbase request is built. Drives the real `fetch_spot_price_with_url`
    /// via wiremock and asserts the outgoing query carries the stripped base,
    /// instead of re-checking `parse_coinbase_response_body` with an
    /// already-stripped symbol (which never exercises the strip at all).
    #[tokio::test]
    async fn coinbase_strips_usdt_suffix() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "SOL",
                "rates": { "USD": "150.0" }
            }
        }"#;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("currency", "SOL"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "SOLUSDT")
            .await
            .unwrap();
        assert_eq!(result, 150 * FLOAT_PRECISION);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/");
        assert_eq!(requests[0].url.query(), Some("currency=SOL"));
    }

    /// #347 / #794 — the "USD" suffix is stripped the same way.
    #[tokio::test]
    async fn coinbase_strips_usd_suffix() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "ADA",
                "rates": { "USD": "0.5" }
            }
        }"#;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("currency", "ADA"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "ADAUSD")
            .await
            .unwrap();
        assert_eq!(result, FLOAT_PRECISION / 2);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/");
        assert_eq!(requests[0].url.query(), Some("currency=ADA"));
    }

    // #363 — verify the USD rate is extracted and scaled to 1e30 precision
    #[test]
    fn test_coinbase_parse_extracts_usd_rate_correctly() {
        let body = r#"{
            "data": {
                "currency": "XLM",
                "rates": {
                    "USD": "1.0",
                    "EUR": "0.9"
                }
            }
        }"#;
        let result = parse_coinbase_response_body(body, "XLM").unwrap();
        assert_eq!(result, FLOAT_PRECISION);
    }

    // ── exact-match USDT/USD regression tests ────────────────────────────────

    /// When the configured coinbase_symbol is exactly "USDT", strip_suffix("USDT")
    /// must NOT produce an empty base currency — the symbol itself should be used.
    #[test]
    fn coinbase_exact_usdt_symbol_uses_symbol_not_empty() {
        let body = r#"{
            "data": {
                "currency": "USDT",
                "rates": { "USD": "1.0" }
            }
        }"#;
        let result = parse_coinbase_response_body(body, "USDT").unwrap();
        assert_eq!(result, FLOAT_PRECISION);
    }

    /// When the configured coinbase_symbol is exactly "USD", strip_suffix("USD")
    /// must NOT produce an empty base currency — the symbol itself should be used.
    #[test]
    fn coinbase_exact_usd_symbol_uses_symbol_not_empty() {
        let body = r#"{
            "data": {
                "currency": "USD",
                "rates": { "USD": "1.0" }
            }
        }"#;
        let result = parse_coinbase_response_body(body, "USD").unwrap();
        assert_eq!(result, FLOAT_PRECISION);
    }

    /// #795 — when the symbol is exactly "USDT", stripping "USDT" would leave an
    /// empty base. `fetch_spot_price_with_url` must fall back to the symbol
    /// itself and query Coinbase for "USDT", never "". Exercises the real
    /// function via wiremock instead of copy-pasting the strip expression into
    /// the test body (which could never catch a regression in the real code).
    #[tokio::test]
    async fn coinbase_exact_usdt_strips_to_self() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "USDT",
                "rates": { "USD": "1.0" }
            }
        }"#;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("currency", "USDT"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "USDT")
            .await
            .unwrap();
        assert_eq!(result, FLOAT_PRECISION);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/");
        assert_eq!(requests[0].url.query(), Some("currency=USDT"));
    }

    /// #795 — same degenerate case for an exact "USD" symbol.
    #[tokio::test]
    async fn coinbase_exact_usd_strips_to_self() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "USD",
                "rates": { "USD": "1.0" }
            }
        }"#;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("currency", "USD"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "USD")
            .await
            .unwrap();
        assert_eq!(result, FLOAT_PRECISION);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/");
        assert_eq!(requests[0].url.query(), Some("currency=USD"));
    }

    // #364 — a response body without a USD key must return MissingUsdRate
    #[test]
    fn test_coinbase_parse_rejects_missing_usd_rate() {
        let body = r#"{
        "data": {
            "currency": "XLM",
            "rates": {
                "EUR": "0.9"
            }
        }
    }"#;
        let err = parse_coinbase_response_body(body, "XLM").unwrap_err();
        assert_eq!(err, CoinbasePriceError::MissingUsdRate);
    }

    /// Test that case-insensitive currency validation works
    #[test]
    fn test_coinbase_currency_case_insensitive() {
        let body = r#"{
            "data": {
                "currency": "btc",
                "rates": { "USD": "50000.0" }
            }
        }"#;
        let result = parse_coinbase_response_body(body, "BTC").unwrap();
        assert_eq!(result, 50000 * FLOAT_PRECISION);
    }

    /// Test that parse_coinbase_http_response validates currency
    #[test]
    fn test_parse_coinbase_http_response_currency_validation() {
        let body = r#"{
            "data": {
                "currency": "BTC",
                "rates": { "USD": "50000.0" }
            }
        }"#;
        let result = parse_coinbase_http_response(200, body, "BTC").unwrap();
        assert_eq!(result, 50000 * FLOAT_PRECISION);
    }

    #[test]
    fn test_parse_coinbase_http_response_wrong_currency() {
        let body = r#"{
            "data": {
                "currency": "ETH",
                "rates": { "USD": "50000.0" }
            }
        }"#;
        let err = parse_coinbase_http_response(200, body, "BTC").unwrap_err();
        assert!(matches!(
            err,
            CoinbasePriceError::CurrencyMismatch { expected, got }
            if expected == "BTC" && got == "ETH"
        ));
    }

    // ── HTTP-level wiremock tests ─────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_spot_price_strips_usdt_suffix_success() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "BTC",
                "rates": { "USD": "50000.0" }
            }
        }"#;

        // "BTCUSDT" → base "BTC" → ?currency=BTC
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("currency", "BTC"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "BTCUSDT")
            .await
            .unwrap();
        assert_eq!(result, 50000 * FLOAT_PRECISION);
    }

    #[tokio::test]
    async fn fetch_spot_price_strips_usd_suffix_success() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "ETH",
                "rates": { "USD": "3000.0" }
            }
        }"#;

        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("currency", "ETH"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "ETHUSD")
            .await
            .unwrap();
        assert_eq!(result, 3000 * FLOAT_PRECISION);
    }

    #[tokio::test]
    async fn fetch_spot_price_no_suffix_success() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "XLM",
                "rates": { "USD": "1.0" }
            }
        }"#;

        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("currency", "XLM"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        // Exercise the public entry point, not just the URL-injecting twin:
        // the live path must take its URL from the caller (#1264).
        let result = super::fetch_spot_price(&base_url, "XLM").await.unwrap();
        assert_eq!(result, FLOAT_PRECISION);
    }

    #[tokio::test]
    async fn fetch_spot_price_404_returns_http_error() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let err = super::fetch_spot_price_with_url(&base_url, "BTC")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            CoinbasePriceError::HttpError { status: 404, .. }
        ));
    }

    #[tokio::test]
    async fn fetch_spot_price_500_returns_http_error() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let err = super::fetch_spot_price_with_url(&base_url, "BTC")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            CoinbasePriceError::HttpError { status: 500, .. }
        ));
    }

    // #1566 — when the response body reports a different currency than the one
    // requested, fetch must surface CurrencyMismatch (non-retryable) end to end.
    #[tokio::test]
    async fn fetch_spot_price_currency_mismatch_returns_error() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "ETH",
                "rates": { "USD": "3000.0" }
            }
        }"#;

        Mock::given(method("GET"))
            .and(query_param("currency", "BTC"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/", server.uri());
        let err = super::fetch_spot_price_with_url(&base_url, "BTC")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            CoinbasePriceError::CurrencyMismatch { expected, got }
            if expected == "BTC" && got == "ETH"
        ));
    }

    /// #706 / #1264 — the production `COINBASE_EXCHANGE_RATES_URL` ends in
    /// `?currency=`. That suffix is trimmed and the currency is sent as a
    /// real query parameter. The request shape no longer depends on whether
    /// the base URL happens to contain this substring.
    #[tokio::test]
    async fn fetch_spot_price_production_url_shape_uses_query_param_branch() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "BTC",
                "rates": { "USD": "50000.0" }
            }
        }"#;

        Mock::given(method("GET"))
            .and(path("/v2/exchange-rates"))
            .and(query_param("currency", "BTC"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        // Same shape as the real COINBASE_EXCHANGE_RATES_URL constant.
        let base_url = format!("{}/v2/exchange-rates?currency=", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "BTCUSDT")
            .await
            .unwrap();
        assert_eq!(result, 50000 * FLOAT_PRECISION);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/v2/exchange-rates");
        assert_eq!(
            requests[0].url.query(),
            Some("currency=BTC"),
            "currency must be sent as a query parameter, not concatenated into the path"
        );
    }

    /// #1264 — a plain `http://host:port/path` base URL contains neither
    /// magic substring, so the old sniffing code appended the currency to the
    /// path. The request shape is now fixed: the path is preserved and the
    /// currency is always a query parameter.
    #[tokio::test]
    async fn plain_base_url_sends_currency_as_query_parameter() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = r#"{
            "data": {
                "currency": "BTC",
                "rates": { "USD": "50000.0" }
            }
        }"#;

        Mock::given(method("GET"))
            .and(path("/path"))
            .and(query_param("currency", "BTC"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;

        let base_url = format!("{}/path", server.uri());
        let result = super::fetch_spot_price_with_url(&base_url, "BTC")
            .await
            .unwrap();
        assert_eq!(result, 50000 * FLOAT_PRECISION);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/path");
        assert_eq!(requests[0].url.query(), Some("currency=BTC"));
    }
}
