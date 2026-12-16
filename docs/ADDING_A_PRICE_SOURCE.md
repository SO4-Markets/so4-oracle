# Adding a new price source

Steps to introduce a new market-data provider alongside `binance`, `coinbase`,
`pyth`, and `fixed`. The price loop dispatches on the source name string in
`oracle/src/price_loop.rs`; everything else is config and a small fetch module.

## 1. Fetch module

Add `oracle/src/<source>.rs` exporting:

- a typed error enum (e.g. `FooPriceError`) with a `Retryable` impl matching
  the pattern in `oracle/src/binance.rs` / `coinbase.rs` — network errors and
  HTTP 408/425/429/5xx are retryable, 4xx other than those are permanent;
- `pub async fn fetch_spot_prices(...) -> Result<..., FooPriceError>` (or a
  single-symbol variant), returning integer prices in the same fixed-point
  scale as the existing sources (see `fixed.rs` / `prices.rs`).

Register the module in `oracle/src/lib.rs` (or `main.rs`'s module tree).

## 2. Error plumbing

In `oracle/src/price_loop.rs`:

- add a variant to `PriceSourceError` (e.g. `Foo(crate::foo::FooPriceError)`);
- extend its `Display` and `Retryable` impls.

## 3. Dispatch

In `fetch_source_price`'s `match source` arm, add `"foo" => { ... }` that
reads the per-token symbol/id from `TokenConfig`, calls your fetch function,
and maps the error into `PriceSourceError::Foo`. The arm must return
`PriceWithObservationTime` (price + observation timestamp).

## 4. Config schema

In `shared/config/src/lib.rs` `TokenConfig`, add the per-token field (e.g.
`pub foo_symbol: Option<String>`) with serde rename as needed.

In `oracle/src/config.rs` token validation (the `match source` over
`token.sources`), require the new field when `"foo"` is listed — copy the
`binance_symbol` / `coinbase_symbol` / `pyth_feed_id` arms. Also allow the
name in whatever list validates `sources` membership.

Optional: add a base-URL override env var (pattern: `BINANCE_BASE_URL`) and
wire it through `Config` + `PriceSourceUrls` so tests can point at a mock
(#1264).

## 5. Docs and sample config

- `docs/ENVIRONMENT.md`: document the new symbol field and any env vars.
- `config/tokens.json`: add the source to a token's `sources` list together
  with its symbol field, or add a new token using it.

## 6. Tests

Follow the existing unit tests in `oracle/src/<source>.rs` (success, HTTP
error, retryability of 429) and add a validation test in `config.rs` for the
required-field rule. Do not run the test suite locally; rely on CI.

## Notes

- `min_sources` must stay ≤ the token's `sources.len()`; with ≥3 sources the
  percentile spread path in `prices.rs` engages.
- Source names are plain strings; unknown names fail at config validation with
  `PriceSourceError::Unsupported` at fetch time.
- Keep the request pattern batch-friendly if the provider allows it — see the
  note on `DEFAULT_PRICE_LOOP_MS` in `oracle/src/config.rs` for the API tier
  implied by the default 1 s refresh.
