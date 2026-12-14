# FX — Exchange Rates: Providers, Storage & Lookup

- **Prefix**: `FX`
- **Layer**: `domain`
- **Unit under test**: `domain::fx::{ExchangeRate, RateProvider, lookup_rate}` (Layer 1); `infrastructure::exchange_rates::{BnmProvider, FrankfurterProvider}` against recorded fixtures (Layer 1, no network); rules marked **(2a)** run against PG16 (`infrastructure/tests`), rules marked **(2b)** against `lambdas/ledger_service` (read API) or `lambdas/exchange_rate_fetcher` via their handlers
- **Test seam**: `Layer 1 (Pure Domain)` unless the rule is marked (2a) or (2b)
- **Format**: `T` (Case Table)
- **Test target**: `domain/tests/fx_exchange_rates.rs` (Layer 1); `infrastructure/tests/` and `lambdas/{ledger_service,exchange_rate_fetcher}/tests/` for (2a)/(2b)
- **Sources**: [ADR-0015](../../../documentation/decisions/0015-multi-currency-live-exchange-rates.md), [ADR-0016](../../../documentation/decisions/0016-pluggable-exchange-rate-providers.md) and its amendment 2026-12-10 (Accepted), [ADR-0023](../../../documentation/decisions/0023-domain-crate-bounded-context-modules.md) amendment 2026-12-10 (Accepted), [ADR-0005](../../../documentation/decisions/0005-decimal-precision-money.md), [`sprint_5_plan.md`](../../../documentation/roadmap/sprint-5/sprint_5_plan.md) `S5-P0-7`, `S5-P0-9` (decided 2026-12-10)
- **Slices**: Sprint 5 B3 `FX-01..07`

> All rules were drafted and **approved as written by the human on 2026-12-10**, and became `Approved` with their 1:1 tests in Sprint 5 B3: `FX-01`, `FX-04` in `domain/tests/fx_exchange_rates.rs`; `FX-02`, `FX-03` in `infrastructure/tests/fx_providers.rs`; `FX-05` in `infrastructure/tests/exchange_rate_repository_pg.rs`; `FX-06` in `lambdas/exchange_rate_fetcher/tests/fetcher.rs`; `FX-07` in `lambdas/ledger_service/tests/exchange_rates_api.rs`.

---

## Vocabulary

| Term | Meaning / API Symbol | Concrete Representation |
| :--- | :--- | :--- |
| `ExchangeRate` | `domain::fx::ExchangeRate` | `provider: RateProvider`, `base_currency: CurrencyCode`, `quote_currency: CurrencyCode`, `rate: Decimal` (`> 0`, at most 8 decimal places), `rate_date: NaiveDate`. Meaning: **`1 quote_currency = rate base_currency`** |
| `RateProvider` | `domain::fx::RateProvider` | `Bnm` (wire/DB `"bnm"`), `Ecb` (`"ecb"`) |
| Stored row | `exchange_rates` | `id` (UUID v7), `provider`, `base_currency`, `quote_currency`, `rate NUMERIC(18,8)`, `rate_date DATE`, `fetched_at TIMESTAMPTZ`; unique `(provider, base_currency, quote_currency, rate_date)` |
| `lookup_rate` | `domain::fx::lookup_rate(rows, base, quote, on_date)` | Pure function over candidate rows → `Option<LookedUpRate { rate, rate_date, provider, is_derived }>` |
| `ExchangeRateProvider` | `infrastructure` trait (ADR-0016) | `BnmProvider` (official CSV, `base = MDL`), `FrankfurterProvider` (ECB JSON, `from=EUR`) |
| Pair label | used in `missing_pairs` | `"{quote}/{base}"`, e.g. `"EUR/MDL"` (same format as `LN-45`) |

---

## Rules

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `FX-01` | `Approved` | `adr:0016` | — | `ExchangeRate::new(provider, base, quote, rate, rate_date)` with (a) `Bnm`, `MDL`, `EUR`, `19.3456`; (b) `rate = 0` or `−1.5`; (c) `base == quote` (`EUR`, `EUR`); (d) `rate = 0.123456789` | (a) `Ok`. (b) and (c) `Err(DomainError::InvalidExchangeRate { .. })`. (d) `Ok` with `rate == 0.12345679` (rounded half-even to 8 decimal places, `ADR-0005`: `Decimal` only, never `f64`) |
| `FX-02` | `Approved` | `adr:0016` | Recorded BNM CSV fixture for official date `2026-12-10` (semicolon-separated, comma decimals, CRLF) containing `Euro;978;EUR;1;19,3456`, `Japanese Yen;392;JPY;100;10,8418`, `Russian Ruble;643;RUB;10;2,1405`; then a fixture with one row `Euro;978;EUR;1;abc` | `BnmProvider::parse(fixture, requested_date = 2026-12-10)` | First: 3 rates, all `provider = Bnm`, `base_currency = MDL`, `rate_date = 2026-12-10`: `EUR` `19.3456`, `JPY` `0.108418` (`10.8418 / 100`), `RUB` `0.21405` (`2.1405 / 10`). Second: `Err(ProviderError::Parse { .. })`; nothing from that file is stored (official data is all-or-nothing) |
| `FX-03` | `Approved` | `adr:0016` | Recorded Frankfurter fixture `{"amount":1.0,"base":"EUR","date":"2026-12-09","rates":{"USD":1.0512,"GBP":0.8312}}`, requested on `2026-12-10` (ECB has no rate for that day yet) | `FrankfurterProvider::parse(fixture)` | 2 rates, `provider = Ecb`, `quote_currency = EUR`, `rate_date = 2026-12-09` (the date in the body, not the request date): `base USD rate 1.0512`, `base GBP rate 0.8312`. Numbers are parsed from the JSON text into `Decimal` without passing through `f64` (`1.0512` stays exactly `1.0512`) |
| `FX-04` | `Approved` | `adr:0016` | Stored rows: `bnm MDL/EUR 19.30 @2026-12-08`; `bnm MDL/EUR 19.35 @2026-12-10`; `ecb MDL/EUR 19.40 @2026-12-10`; `bnm MDL/USD 18.40 @2026-12-10`; `bnm MDL/RON 4.05 @2026-12-09`; `ecb USD/EUR 1.0512 @2026-12-09` (notation `base/quote rate @rate_date`) | `lookup_rate(rows, base, quote, on_date)` for (a) `MDL, EUR, 2026-12-10`; (b) `MDL, EUR, 2026-12-09`; (c) `MDL, EUR, 2026-12-07`; (d) `EUR, MDL, 2026-12-10`; (e) `USD, EUR, 2026-12-10`; (f) `EUR, USD, 2026-12-10`; (g) `RON, USD, 2026-12-10`; (h) `MDL, GBP, 2026-12-10` | (a) `19.35`, `rate_date 2026-12-10`, `bnm` (beats `ecb` on the same date), `is_derived: false`. (b) `19.30 @2026-12-08` (greatest `rate_date <= on_date`). (c) `None`. (d) inverse `1 / 19.35 = 0.05167959`, `@2026-12-10`, `bnm`, `is_derived: true`. (e) direct `1.0512 @2026-12-09`, `ecb` (a direct row beats a cross rate). (f) inverse `0.95129376 @2026-12-09`, `ecb`, derived. (g) cross via `MDL`: `rate(MDL←USD) / rate(MDL←RON) = 18.40 / 4.05 = 4.54320988`, `rate_date = 2026-12-09` (the older of the two), `bnm`, derived. (h) `None`. Derived rates are rounded half-even to 8 decimal places; the cross step uses `bnm` rows only |
| `FX-05` | `Approved` | `adr:0016` | **(2a)** Empty `exchange_rates` | `ExchangeRateRepository::store_all` with `bnm MDL/EUR 19.35 @2026-12-10` twice, then with `bnm MDL/EUR 19.99 @2026-12-10`, then `ecb MDL/EUR 19.40 @2026-12-10` | First call inserts 1 row and reports `inserted = 1`; the second and third report `inserted = 0` and the stored rate stays `19.35` (insert-only, `ON CONFLICT DO NOTHING`); the `ecb` row is inserted next to it. Every stored `id` is UUID v7 |
| `FX-06` | `Approved` | `adr:0016` | **(2b)** `exchange_rate_fetcher` with both providers stubbed: (a) both succeed; (b) BNM succeeds, Frankfurter returns HTTP `503`; (c) run (a) twice on the same day | Invoke the scheduled handler on `2026-12-10` | (a) rows of both providers stored; handler `Ok`. (b) BNM rows stored; handler returns `Err` (so the scheduler's retry/DLQ and alarm fire) and emits the `FailedRateFetches` metric with `provider = ecb`. (c) the second run stores 0 rows and returns `Ok`. A provider failure never blocks transaction recording (ADR-0016 compliance) |
| `FX-07` | `Approved` | `adr:0015` | **(2b)** Rows as in `FX-04`; caller is any member of the family (`Owner`, `Member`, `Child`, any `Guest`) | `GET /exchange-rates?base_currency=MDL&quote_currency=EUR&date=2026-12-10`; then without `date`; then `base_currency=MDL&quote_currency=GBP`; then `base_currency=MDL` only | First: `200 { "base_currency": "MDL", "quote_currency": "EUR", "rate": "19.35000000", "rate_date": "2026-12-10", "provider": "bnm", "is_derived": false }` (ADR-0025: snake_case, decimal as string, `_date` = `YYYY-MM-DD`). Without `date`: the lookup uses today's date (UTC). `GBP`: `422 EXCHANGE_RATE_UNAVAILABLE` with `missing_pairs: ["GBP/MDL"]`. Missing `quote_currency`: `400`. No `X-Family-Id` or no membership: `401` / `403` as for every family route |

---

## Open Questions

None.

---

## Findings

| # | Location | Code Says | Doc / Spec Says | Impact |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `infrastructure/src/repositories/exchange_rate_reader.rs` | `ORDER BY fetched_at DESC LIMIT 1`, direct pair only | `FX-04`: by `rate_date <= on_date`, provider priority, inverse and cross rates | **Resolved (B3)**: replaced by `exchange_rate_repository.rs` (`DsqlExchangeRateRepository`); `ledger::ExchangeRateReader::find_rate(base, quote, on_date) -> Option<DatedRate { rate, rate_date }>` applies `lookup_rate` |
| 2 | ADR-0016 "Provider Configuration" | `EXCHANGE_RATE_PROVIDER` + `EXCHANGE_RATE_FALLBACK` (one provider at a time) | Amendment 2026-12-10: both providers run, each for its own pairs | **Resolved (B3)**: `exchange_rate_fetcher` reads only `EXCHANGE_RATE_BNM_BASE_URL` and `EXCHANGE_RATE_FRANKFURTER_BASE_URL` (both optional, defaulting to the public hosts) |
| 3 | `FrankfurterProvider` URL | `GET {base}/{YYYY-MM-DD}?from=EUR` | ADR-0016 amendment names `/latest?from=EUR` | Same data: the dated endpoint answers with the latest ECB date on or before the requested day, and the body's `date` is stored (`FX-03`). Using the date keeps the request tied to the run's day |
| 4 | `FX-07` "no `X-Family-Id`" | `400 MISSING_FAMILY_ID` (no claims `401 MISSING_CLAIMS`, non-member `403 USER_NOT_IN_FAMILY`) | "`401` / `403` as for every family route" | The rule defers to the shared family-route guard; the test asserts the guard's actual codes |
