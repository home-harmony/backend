# BG — Monthly Budget Draft & Owner Approval

> Drafted 2026-12-14 from the Sprint 6 Phase 0 decisions; awaiting human approval.
> Sources: [ADR-0013](../../../documentation/decisions/0013-budget-owner-approval-flow.md) (draft → active lifecycle), [ADR-0010](../../../documentation/decisions/0010-insurance-linked-recurring-payment.md) (TDS, `DebtServiceCost`), [`sprint_6_plan.md` §5](../../../documentation/roadmap/sprint-6/sprint_6_plan.md) `S6-P0-7`, `-8`, `-9`, `-10`, `-12` (all decided A by the human on 2026-12-14). `Origin: doc:documentation/roadmap/sprint-6/sprint_6_plan.md` marks a rule that rests on those human decisions.

- **Prefix**: `BG`
- **Layer**: `api`
- **Unit under test**: `budget_service` HTTP router (`POST /budget/{year}/{month}`, `GET /budget/{year}/{month}`, `PUT /budget/{year}/{month}/envelopes`, `POST /budget/{year}/{month}/approve`) and the `domain::budget` seeding service `seed_draft`
- **Test seam**: `Layer 2b (Axum oneshot + fakes)`; seeding and TDS arithmetic may also be covered at `Layer 1 (Pure Domain)` where the rule says so
- **Format**: `U` (Use Case)
- **Test target**: `api/tests/bg_budget_approval.rs` (+ `domain/tests`, `lambdas/budget_service/tests` where the rule says so)

---

## Vocabulary

| Term | Meaning / API Symbol | Concrete Representation |
| :--- | :--- | :--- |
| `MonthlyBudget` | `domain::budget::MonthlyBudget` | One per `(family_id, year_month)`; `status`, `total_income_expected` (home currency), envelopes, `approved_by`, `approved_at` |
| `BudgetStatus` | `domain::budget::BudgetStatus` | `Draft` → `Active` (wire `"draft"` / `"active"`); no transition back |
| `BudgetEnvelope` | `domain::budget::BudgetEnvelope` | `kind` (`committed` \| `discretionary`), `category_id`, `limit_amount` (home currency, ≥ 0), `order_index`, `alert_threshold_percent` (1..=100, default 80) |
| `YearMonth` | path `{year}/{month}`, wire `year_month` | `"YYYY-MM"`, e.g. `"2027-01"`; month `1..=12` |
| Home currency | `family_families.home_currency` | `MDL` in every rule below |
| Monthly share | `domain::recurring` (contract §Schedules) | monthly = amount; quarterly = amount / 3; annual = amount / 12 (half-even, 2 dp); irregular = 0 |
| `DebtServiceCost` | `LinkedObligationsReader` + loan | `loan.monthly_payment + Σ monthly share of active, non-deleted insurance linked to the loan` (a loan absent from `obligations_by_loan` adds `0`); counted for `active` and `paused` loans (not `paid_off`, not deleted); converted to home currency at the read day's rate, as `LN-61` |
| `loan_payments` line | GET response field | Computed, not stored: `amount` = Σ `monthly_payment` of `active` and `paused` loans (not `paid_off`, not deleted), converted at the read day's rate; `spent` = Σ the month's non-reversed `loan_payment` ledger rows, each converted at its own date's rate |
| `spent` | per envelope, on read | Σ the month's non-reversed `expense` ledger rows of the family in the envelope's category, each converted to home currency at its `occurred_at` date's rate (`FX-04` lookup) |
| TDS | `true_disposable_surplus` (field name: Open Question 1) | `total_income_expected − Σ monthly share of unlinked active recurring (converted) − total_discretionary_limit − Σ DebtServiceCost (converted)`; signed money |
| Rate notation | `exchange_rates` row | `bnm MDL/EUR 19.40 @2027-01-02` = 1 EUR is 19.40 MDL, `rate_date` 2027-01-02 (same as `FX-04`) |
| Pair label | `missing_pairs` entry | `"{quote}/{base}"`, e.g. `"USD/MDL"` (same as `FX-04`, `LN-45`) |
| Events | `domain::budget` event enum, wrapped by `DomainEvent` | `BudgetDraftCreated { family_id, budget_id, year_month, created_by, occurred_at }`, `BudgetApproved { family_id, budget_id, year_month, approved_by, occurred_at }` |
| Error codes | `ApiError.code` | `BUDGET_NOT_FOUND` 404, `BUDGET_ALREADY_ACTIVE` 409, `INVALID_BUDGET_MONTH` 422, `DUPLICATE_ENVELOPE_CATEGORY` 422, `INVALID_ENVELOPE` 422, `CURRENCY_MISMATCH` 422, `CATEGORY_NOT_FOUND` 404, `CATEGORY_DELETED` 410, `CATEGORY_KIND_MISMATCH` 422, `INSUFFICIENT_ROLE` 403 |
| Capabilities | `FamilyMemberCapability` | `ViewBudget` (Owner, Member, Guest with grant `view_budget`; Child denied), `ManageBudget` (Owner only) |

---

## Shared Fixture

Every rule uses this state unless it says otherwise.

- **Family `F`**, `home_currency = MDL`. Members: Owner `O` (member id `M_O`), Member `M`, Child `C`, Guest `G1` with `permissions = [ViewBudget]`, Guest `G0` with `permissions = []`. Family `X` is another family.
- **Categories** (all of family `F`, kind `expense`, not deleted unless noted): `Rent`, `Utilities`, `Insurance`, `Sport`, `Entertainment`, `Groceries`, `Dining`, `Transport`. `Salary` is kind `income`. `X-Food` belongs to family `X`.
- **Exchange rates**: `bnm MDL/EUR 19.40 @2027-01-02`, `bnm MDL/EUR 19.50 @2027-01-10`. No row involving `USD`.
- **Recurring payments of `F`**:
  - `R1` Rent, monthly, `6000.00 MDL`, category `Rent`, active.
  - `R2` Internet, monthly, `250.00 MDL`, category `Utilities`, active.
  - `R3` Electricity, quarterly (`anchor_month = 1`), `900.00 MDL`, category `Utilities`, active (share `300.00`).
  - `R4` Car insurance, annual (`anchor_month = 3`), `120.00 EUR`, category `Insurance`, active, `linked_loan_id = L1` (share `10.00 EUR`).
  - `R5` Gym, irregular, `500.00 MDL`, category `Sport`, active (share `0`, not scheduled).
  - `R6` Streaming, monthly, `150.00 MDL`, category `Entertainment`, **inactive**.
  - `R7` Newspaper, monthly, `80.00 MDL`, category `Entertainment`, **soft-deleted**.
  - Family `X` has an active monthly `999.00 MDL` recurring payment.
- **Loans of `F`**: `L1` Car loan, `EUR`, `monthly_payment 200.00 EUR`, `active`; `L2` Mortgage, `MDL`, `monthly_payment 4000.00 MDL`, `active`; `L3` `MDL`, `monthly_payment 1500.00 MDL`, `paid_off`; `L4` `MDL`, `monthly_payment 700.00 MDL`, soft-deleted.
- **Previous month** `2026-12` budget of `F` (`active`): `total_income_expected 25000.00 MDL`; envelopes committed `Rent 5800.00`; discretionary `Groceries 3000.00` (alert 80, order 3), `Dining 1000.00` (alert 90, order 4).
- **Draft `B`**: the `2027-01` draft produced by `BG-01` + `BG-02` (committed `Rent 6000.00`, `Utilities 550.00`, `Insurance 194.00`; discretionary `Groceries 3000.00`/80, `Dining 1000.00`/90; income `25000.00 MDL`).
- All requests carry `X-Family-Id: F` and the caller's `AuthClaims`; money on the wire is `{ "amount": "12.34", "currency": "MDL" }`.

---

## Rules

### BG-01 — Creating a draft seeds one committed envelope per category of active scheduled recurring payments, converted to home currency
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Shared fixture; no `2027-01` budget for `F`; caller `O` (Owner); clock `2027-01-03T09:00:00Z` (seeding day `2027-01-03`, lookup rate `MDL/EUR 19.40`).
- **When**: `POST /budget/2027/01`.
- **Then**: `201 Created`; body has `year_month == "2027-01"`, `status == "draft"`, `approved_by == null`, `approved_at == null`, and exactly three `committed` envelopes: `Rent 6000.00 MDL` (`R1`), `Utilities 550.00 MDL` (`R2 250.00 + R3 900.00 / 3 = 300.00`), `Insurance 194.00 MDL` (`R4 120.00 EUR / 12 = 10.00 EUR × 19.40`), each with `alert_threshold_percent == 80`. No envelope for `Sport` (`R5` irregular) or `Entertainment` (`R6` inactive, `R7` deleted); family `X`'s payment is ignored. No envelope for loans (see `BG-09`).
- **Notes**: Linked insurance is seeded in its own category (`R4`). Same domain service the Sprint 7 scheduler will call (`S6-P0-7`).

### BG-02 — Creating a draft copies discretionary envelopes and expected income from the previous month's budget
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: As `BG-01` (previous month `2026-12` crosses the year boundary).
- **When**: `POST /budget/2027/01`.
- **Then**: The new draft also holds discretionary envelopes `Groceries 3000.00 MDL` (`alert_threshold_percent 80`) and `Dining 1000.00 MDL` (`alert_threshold_percent 90`), and `total_income_expected == 25000.00 MDL`. The previous month's committed `Rent 5800.00` is **not** copied (committed limits come only from `BG-01` seeding: `Rent 6000.00`). The `2026-12` budget is unchanged.

### BG-03 — A month with nothing to seed and no previous budget still gets a zero-envelope draft
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Family `F` with no active scheduled recurring payments (only `R5`, `R6`, `R7`), no `2027-05` and no `2027-04` budget; caller `O`.
- **When**: `POST /budget/2027/05`.
- **Then**: `201 Created`; `status == "draft"`, `envelopes == []`, `total_income_expected == { "amount": "0.00", "currency": "MDL" }`.

### BG-04 — Creating a draft is idempotent per month
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B` exists for `2027-01` and the Owner has replaced its envelopes with `[Groceries 2500.00]` (`BG-16`); afterwards `R6` is re-activated. Separately, `2026-12` is `active`. Caller `O`.
- **When**: `POST /budget/2027/01`, then `POST /budget/2026/12`.
- **Then**: Both respond `200 OK` with the existing budget: the `2027-01` response has `B`'s id, `status == "draft"` and envelopes exactly `[Groceries 2500.00]` (no re-seeding, no `Entertainment` envelope); the `2026-12` response is the active budget unchanged. No new budget row is stored and no `BudgetDraftCreated` event is emitted by either call.

### BG-05 — Creating a draft for an invalid month returns 422 `INVALID_BUDGET_MONTH`
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Shared fixture; caller `O`.
- **When**: `POST /budget/2027/13` and `POST /budget/2027/0`; control calls `POST /budget/2027/1` and `POST /budget/2027/12`.
- **Then**: Month `13` and month `0` respond `422` (`application/problem+json`, `code == "INVALID_BUDGET_MONTH"`), store nothing and emit no event. Month `1` and month `12` respond `201 Created` with `year_month` `"2027-01"` and `"2027-12"`.

### BG-06 — Creating a draft emits exactly one `BudgetDraftCreated`
- **Status**: `Draft`
- **Origin**: `adr:0013`
- **Given**: As `BG-01`.
- **When**: `POST /budget/2027/01`.
- **Then**: Exactly one event is published: `BudgetDraftCreated { family_id: F, budget_id: <id in the response>, year_month: "2027-01", created_by: M_O, occurred_at: 2027-01-03T09:00:00Z }`.

### BG-07 — `GET` returns the budget with envelopes, totals, TDS, status and the pending-approval flag
- **Status**: `Draft`
- **Origin**: `adr:0013`
- **Given**: Draft `B`; no ledger rows in `2027-01`; caller `O`; clock `2027-01-08T10:00:00Z` (read-day rate `MDL/EUR 19.40`).
- **When**: `GET /budget/2027/01`.
- **Then**: `200 OK` with `year_month "2027-01"`, `status "draft"`, `pending_approval == true`, `approved_by null`, `approved_at null`, `total_income_expected 25000.00 MDL`; five `envelopes`, each with `id`, `kind`, `category_id`, `limit_amount`, `order_index`, `alert_threshold_percent`, `spent 0.00 MDL`, `remaining` = its limit, `alert_reached false`, `spent_incomplete false`, `missing_pairs []`; `loan_payments { amount: 7880.00 MDL, spent: 0.00 MDL }`; `total_committed 14624.00 MDL` (`6000.00 + 550.00 + 194.00 + 7880.00`); `total_discretionary_limit 4000.00 MDL`; `total_spent 0.00 MDL`; `true_disposable_surplus 6376.00 MDL` (see `BG-14`). Envelopes are listed in ascending `order_index`.
- **Notes**: Field names `pending_approval` and `true_disposable_surplus` are not fixed by the contract (Open Question 1).

### BG-08 — `GET` for a month without a budget returns 404 `BUDGET_NOT_FOUND`
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Shared fixture; no `2027-03` budget; caller `O`.
- **When**: `GET /budget/2027/03`.
- **Then**: `404` (`application/problem+json`, `code == "BUDGET_NOT_FOUND"`); no budget is created by the read.

### BG-09 — Loan minimums appear as the computed `loan_payments` line, never as an envelope
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`. Ledger `loan_payment` rows of `F`: `200.00 EUR` for `L1` at `2027-01-05T12:00:00Z`; `4000.00 MDL` for `L2` at `2027-01-15T12:00:00Z`; `4000.00 MDL` for `L2` at `2027-01-02T12:00:00Z` that was later reversed. Caller `O`; clock `2027-01-20T10:00:00Z` (read-day rate `MDL/EUR 19.50`).
- **When**: `GET /budget/2027/01`.
- **Then**: `loan_payments.amount == 7900.00 MDL` (`L1 200.00 EUR × 19.50 + L2 4000.00`; `L3` paid off and `L4` deleted excluded); `loan_payments.spent == 7880.00 MDL` (`200.00 EUR × 19.40` at `2027-01-05`'s rate `+ 4000.00`; the reversed payment excluded). No envelope has `kind` other than `committed` / `discretionary`, and no envelope carries the loans. Changing `L2.monthly_payment` to `4100.00` and reading again gives `loan_payments.amount == 8000.00 MDL` without any write to the budget. Pausing `L2` instead and reading again leaves `loan_payments.amount == 7900.00 MDL` (a paused loan still counts).
- **Notes**: `amount` converts at the read day's rate (as `LN-61`), `spent` at each row's date (decided by the lead 2026-12-14).

### BG-10 — Envelope `spent` sums the month's non-reversed expenses in the category, converting each at its own date's rate
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`. Ledger rows in category `Groceries`: `E1` expense `1200.00 MDL` at `2027-01-03T12:00:00Z`; `E2` expense `50.00 EUR` (EUR account) at `2027-01-04T12:00:00Z`; `E3` expense `300.00 MDL` at `2027-01-06T12:00:00Z`, reversed at `2027-01-07`; `E4` expense `400.00 MDL` at `2026-12-31T23:59:59Z`; `E5` expense `250.00 MDL` at `2027-02-01T00:00:00Z`; `E6` expense `100.00 MDL` at `2027-01-31T23:59:59Z`. Family `X` has a `5000.00 MDL` expense dated `2027-01-10` in its own data. Caller `O`; clock `2027-02-02T10:00:00Z` (read-day rate `19.50`).
- **When**: `GET /budget/2027/01`.
- **Then**: The `Groceries` envelope has `spent == 2270.00 MDL` (`E1 1200.00 + E2 50.00 × 19.40 = 970.00 + E6 100.00`; `E2` at its `2027-01-04` rate, not the read-day `19.50` which would give `975.00`), `spent_incomplete == false`, `missing_pairs == []`. `E3` and its reversal, `E4` (previous UTC month), `E5` (next UTC month) and family `X`'s row are excluded.

### BG-11 — A missing exchange rate marks the envelope `spent_incomplete` with `missing_pairs` instead of failing
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`. Ledger rows in category `Dining`: expense `20.00 USD` at `2027-01-04T12:00:00Z` (no `USD` rate, direct, inverse or cross); expense `500.00 MDL` at `2027-01-05T12:00:00Z`. Caller `O`; clock `2027-01-08T10:00:00Z`.
- **When**: `GET /budget/2027/01`.
- **Then**: `200 OK` (never `422 EXCHANGE_RATE_UNAVAILABLE`). The `Dining` envelope has `spent_incomplete == true`, `missing_pairs == ["USD/MDL"]` and `spent == 500.00 MDL` (the rows that could be converted). Every other envelope has `spent_incomplete == false` and `missing_pairs == []`.
- **Notes**: Partial sum and the effect on `total_spent` are guesses (Open Question 4).

### BG-12 — `remaining` is signed and `alert_reached` turns true at the alert threshold
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B` (`Dining` limit `1000.00 MDL`, `alert_threshold_percent 90`); `Dining` expenses for `2027-01` totalling (a) `899.99 MDL`, (b) `900.00 MDL`, (c) `1250.00 MDL`. Caller `O`.
- **When**: `GET /budget/2027/01` in each case.
- **Then**: (a) `remaining 100.01 MDL`, `alert_reached false`. (b) `remaining 100.00 MDL`, `alert_reached true` (`spent ≥ limit × 90 / 100`). (c) `remaining -250.00 MDL`, `alert_reached true`.

### BG-13 — Spending is tracked against a draft exactly as against an active budget
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B` with the `Groceries` ledger rows of `BG-10`; caller `O`; clock `2027-02-02T10:00:00Z`.
- **When**: `GET /budget/2027/01`, then `POST /budget/2027/01/approve`, then `GET /budget/2027/01` again.
- **Then**: The first read has `status "draft"`, `pending_approval true` and `Groceries.spent == 2270.00 MDL`; the second read has `status "active"`, `pending_approval false` and the same `Groceries.spent == 2270.00 MDL`, `remaining 730.00 MDL`.
- **Notes**: `S6-P0-9` A, following ADR-0013's "Pending Owner Approval" banner.

### BG-14 — TDS is income minus unlinked recurring shares, discretionary limits and debt service costs
- **Status**: `Draft`
- **Origin**: `adr:0010`
- **Given**: Draft `B`; caller `O`; clock `2027-01-08T10:00:00Z` (read-day rate `MDL/EUR 19.40`).
- **When**: `GET /budget/2027/01`.
- **Then**: `true_disposable_surplus == 6376.00 MDL`, where: income `25000.00`; unlinked active recurring shares `6550.00` (`R1 6000.00 + R2 250.00 + R3 300.00 + R5 0.00`; `R4` is linked and counted in `DebtServiceCost`; `R6`, `R7` excluded); discretionary limits `4000.00`; `Σ DebtServiceCost 8074.00` (`L1 (200.00 + R4 10.00) EUR × 19.40 = 4074.00` `+ L2 4000.00`). `25000.00 − 6550.00 − 4000.00 − 8074.00 = 6376.00`.
- **Notes**: Unlinked recurring shares are read live from the recurring registry, not from committed envelope limits. `DebtServiceCost` is converted at the read day's rate and includes paused loans (none in the fixture; `L3` paid off and `L4` deleted are excluded). Origin also `S6-P0-10`.

### BG-15 — TDS may be negative and is reported as signed money
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B` after `PUT /budget/2027/01/envelopes` kept the same five envelopes and set `total_income_expected` to `15000.00 MDL`; caller `O`; clock `2027-01-08T10:00:00Z`.
- **When**: `GET /budget/2027/01`.
- **Then**: `200 OK` with `true_disposable_surplus == { "amount": "-3624.00", "currency": "MDL" }` (`15000.00 − 6550.00 − 4000.00 − 8074.00`); no error.

### BG-16 — `PUT …/envelopes` replaces the whole envelope set and the expected income of a draft
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` with `{ "total_income_expected": { "amount": "26000.00", "currency": "MDL" }, "envelopes": [ { "kind": "committed", "category_id": Rent, "limit_amount": { "amount": "6000.00", "currency": "MDL" }, "order_index": 0 }, { "kind": "discretionary", "category_id": Groceries, "limit_amount": { "amount": "2500.00", "currency": "MDL" }, "order_index": 1, "alert_threshold_percent": 75 }, { "kind": "discretionary", "category_id": Transport, "limit_amount": { "amount": "0.00", "currency": "MDL" }, "order_index": 2 } ] }`.
- **Then**: `200 OK`; a following `GET` shows exactly three envelopes in that order: `Rent 6000.00` (committed, alert 80), `Groceries 2500.00` (alert 75), `Transport 0.00` (alert 80 by default); `Utilities`, `Insurance` and `Dining` are gone; `total_income_expected == 26000.00 MDL`; `total_discretionary_limit == 2500.00 MDL`; `status` stays `"draft"`. An empty `envelopes` array is accepted and leaves zero envelopes.

### BG-17 — A repeated category in the envelope set returns 422 `DUPLICATE_ENVELOPE_CATEGORY`
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` whose `envelopes` contain `Groceries 2000.00` (discretionary) and `Groceries 500.00` (committed).
- **Then**: `422` (`code == "DUPLICATE_ENVELOPE_CATEGORY"`); `B`'s five envelopes and income are unchanged.

### BG-18 — An envelope category outside the family returns 404 `CATEGORY_NOT_FOUND`
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` with one envelope whose `category_id` is (a) `X-Food` (family `X`), (b) a random v4 UUID that matches no category.
- **Then**: Both respond `404` (`code == "CATEGORY_NOT_FOUND"`) without revealing family `X`'s data; `B` is unchanged.

### BG-19 — An envelope category that is not of kind `expense` returns 422 `CATEGORY_KIND_MISMATCH`
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` with one envelope in category `Salary` (kind `income`).
- **Then**: `422` (`code == "CATEGORY_KIND_MISMATCH"`, the existing ledger code); `B` is unchanged.

### BG-20 — Envelope limits must be zero or more
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` with a single `Groceries` envelope whose `limit_amount` is (a) `-0.01 MDL`, (b) `0.00 MDL`.
- **Then**: (a) `422` (`code == "INVALID_ENVELOPE"`), `B` unchanged. (b) `200 OK`, the envelope is stored with `limit_amount 0.00 MDL`.

### BG-21 — Limits and expected income must be in the family's home currency
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` with (a) a `Groceries` envelope `limit_amount 150.00 EUR` and income `25000.00 MDL`; (b) all limits in `MDL` and `total_income_expected 1300.00 EUR`.
- **Then**: Both respond `422` (`code == "CURRENCY_MISMATCH"`); `B` is unchanged.

### BG-22 — `alert_threshold_percent` accepts 1..=100 and defaults to 80
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` with a single `Groceries` envelope whose `alert_threshold_percent` is (a) `0`, (b) `101`, (c) `1`, (d) `100`, (e) omitted.
- **Then**: (a) and (b) `422` (`code == "INVALID_ENVELOPE"`), `B` unchanged. (c), (d), (e) `200 OK` with stored `alert_threshold_percent` `1`, `100`, `80`.

### BG-23 — Envelopes are returned in the `order_index` the Owner set
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; caller `O`; `PUT /budget/2027/01/envelopes` sent envelopes in array order `Dining (order_index 2)`, `Rent (order_index 0)`, `Groceries (order_index 1)`.
- **When**: `GET /budget/2027/01`.
- **Then**: `envelopes` are listed `Rent`, `Groceries`, `Dining`, with `order_index` `0`, `1`, `2`.

### BG-24 — Editing envelopes of an active budget returns 409 `BUDGET_ALREADY_ACTIVE`
- **Status**: `Draft`
- **Origin**: `adr:0013`
- **Given**: The `2026-12` budget is `active`; caller `O`.
- **When**: `PUT /budget/2026/12/envelopes` with a valid body (`Groceries 3500.00 MDL`, income `25000.00 MDL`).
- **Then**: `409` (`code == "BUDGET_ALREADY_ACTIVE"`); the `2026-12` envelopes and income are unchanged.

### BG-25 — Editing or approving a month without a budget returns 404 `BUDGET_NOT_FOUND`
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: No `2027-03` budget; caller `O`.
- **When**: `PUT /budget/2027/03/envelopes` with a valid body; `POST /budget/2027/03/approve`.
- **Then**: Both respond `404` (`code == "BUDGET_NOT_FOUND"`); no budget is created and no event is emitted.

### BG-26 — The Owner approves a draft, which becomes active with `approved_by` and `approved_at`
- **Status**: `Draft`
- **Origin**: `adr:0013`
- **Given**: Draft `B`; caller `O`; clock `2027-01-04T08:30:00Z`.
- **When**: `POST /budget/2027/01/approve`.
- **Then**: `200 OK` with `status "active"`, `pending_approval false`, `approved_by == M_O`, `approved_at == "2027-01-04T08:30:00Z"`; envelopes and income are unchanged; a following `GET` returns the same values.

### BG-27 — Approving an active budget returns 409 `BUDGET_ALREADY_ACTIVE`
- **Status**: `Draft`
- **Origin**: `adr:0013`
- **Given**: `B` approved by `O` at `2027-01-04T08:30:00Z` (`BG-26`); caller `O`; clock `2027-01-05T09:00:00Z`.
- **When**: `POST /budget/2027/01/approve`.
- **Then**: `409` (`code == "BUDGET_ALREADY_ACTIVE"`); `approved_at` stays `2027-01-04T08:30:00Z`, `approved_by` stays `M_O`; no `BudgetApproved` event is emitted.
- **Notes**: No reopen in Sprint 6 (`S6-P0-8`).

### BG-28 — Approving emits exactly one `BudgetApproved`
- **Status**: `Draft`
- **Origin**: `adr:0013`
- **Given**: As `BG-26`.
- **When**: `POST /budget/2027/01/approve`.
- **Then**: Exactly one event is published: `BudgetApproved { family_id: F, budget_id: B.id, year_month: "2027-01", approved_by: M_O, occurred_at: 2027-01-04T08:30:00Z }`.

### BG-29 — Owner, Member and a Guest with `ViewBudget` can read the budget
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; callers `O`, `M`, `G1` (`[ViewBudget]`) in turn.
- **When**: `GET /budget/2027/01`.
- **Then**: Every caller gets `200 OK` with the same body as `BG-07`.

### BG-30 — Child and a Guest without `ViewBudget` cannot read the budget
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; callers `C` (Child), `G0` (`[]`), and a Guest with `[ViewLoans, ViewAllTransactions]` in turn.
- **When**: `GET /budget/2027/01`.
- **Then**: Every call responds `403` (`application/problem+json`, `code == "INSUFFICIENT_ROLE"`).

### BG-31 — Only the Owner can create a draft, edit envelopes or approve
- **Status**: `Draft`
- **Origin**: `adr:0013`
- **Given**: Shared fixture with draft `B` for `2027-01` and no `2027-02` budget; callers `M` (Member), `C` (Child), and a Guest with all 10 `GuestPermission` flags (including `ViewBudget`) in turn.
- **When**: `POST /budget/2027/02`, `PUT /budget/2027/01/envelopes` with a valid body, `POST /budget/2027/01/approve`.
- **Then**: Every call responds `403` (`code == "INSUFFICIENT_ROLE"`); no `2027-02` budget exists, `B` stays `draft` with its five envelopes, and no event is emitted.
- **Notes**: `ManageBudget` capability (`S6-P0-12`); the matching `FM` rows live in `family-rbac.md`.

### BG-32 — A soft-deleted envelope category returns 410 `CATEGORY_DELETED`
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-6/sprint_6_plan.md`
- **Given**: Draft `B`; category `Transport` of family `F` soft-deleted; caller `O`.
- **When**: `PUT /budget/2027/01/envelopes` with `B`'s five envelopes plus `Transport 200.00 MDL` (discretionary).
- **Then**: `410` (`code == "CATEGORY_DELETED"`, the existing ledger code); `B`'s five envelopes and income are unchanged.
- **Notes**: Decided by the lead 2026-12-14 (former Open Question 6).

---

## Open Questions

1. **Q1 (`BG-07`, `BG-13`, `BG-14`, `BG-15`, `BG-26`)**: Response field names are not in the contract: `pending_approval` (or derive it from `status` on the client only?) and `true_disposable_surplus` (or `tds`?). Is the `PUT` / `approve` response the full budget body (as assumed) or `204`?
2. **Q2 (`BG-01`, `BG-02`)**: Seeding details: (a) `order_index` of seeded committed envelopes (by category name? by recurring creation?) and whether discretionary envelopes keep the previous month's `order_index`; (b) when a previous-month discretionary category is now also a committed category, does the committed envelope win and the discretionary one get dropped?; (c) "previous month's budget" — `draft` or `active` both count (assumed yes); (d) rounding of conversions (assumed half-even 2 dp after multiplying); (e) a seeding-day rate is missing for a foreign recurring payment — fail the create (`422 EXCHANGE_RATE_UNAVAILABLE`) or seed without it?
3. **Q3 (`BG-14`)**: Do unlinked recurring shares also convert at the read day's rate (assumed, like `DebtServiceCost`)? What happens to TDS when a rate is missing on read?
4. **Q4 (`BG-11`)**: With a missing rate, does `spent` sum only the convertible rows (assumed) and does the budget also expose a top-level `spent_incomplete` for `total_spent`? Does `total_spent` include `loan_payments.spent` (assumed yes)?
5. **Q5 (`BG-12`)**: `alert_reached` for an envelope with `limit_amount 0.00` (spent `0.00` → false? spent `0.01` → true?).
6. **Q6 (`BG-18`)**: Are system categories (`family_id NULL`, kind `expense`) allowed in envelopes (assumed yes)?
7. **Q7 (`BG-20`, `BG-21`, `BG-23`)**: Negative `total_income_expected` → `INVALID_ENVELOPE` or `NEGATIVE_AMOUNT`? More than 2 decimal places in a limit? Negative or duplicate `order_index` — rejected or allowed (and the tie-break order)? Is a client allowed to change an envelope's `kind` or a committed limit (assumed yes: replace-all)?
8. **Q8 (`BG-05`)**: Are zero-padded and unpadded months both accepted (`/2027/01` and `/2027/1`, assumed yes)? Non-numeric month (`/2027/jan`) → `422 INVALID_BUDGET_MONTH` or `400`? Year bounds? Order of checks when a non-Owner sends an invalid month (assumed `403` first)?

**Resolved** (2026-12-14, review by the lead):

- **Q3, partly (conversion dates, paused loans)**: `loan_payments.amount` and `DebtServiceCost` convert at the read day's rate (as `LN-61`); `loan_payments.spent` converts each row at its own date's rate; paused loans count in `loan_payments` and `DebtServiceCost` (`BG-09`, `BG-14`).
- **Q6, partly (deleted or wrong-kind category)**: soft-deleted category → `410 CATEGORY_DELETED` (`BG-32`); wrong kind → `422 CATEGORY_KIND_MISMATCH` (`BG-19`).

---

## Findings

| # | Location | Code Says | Doc / ADR Says | Impact |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `documentation/decisions/0013-budget-owner-approval-flow.md` | — | Drafts are created only by the 1st-of-month scheduler | `S6-P0-7` adds `POST /budget/{y}/{m}`; ADR-0013 amendment (`Proposed`) needed |
| 2 | `backend/migrations/20260616000015_*` | `budget_envelopes` has no `kind` column | `S6-P0-8`: `kind` (`committed` / `discretionary`) | In-place column needed before `BG-01`, `BG-16` |
| 3 | `documentation/domain/bounded-contexts.md` (`MonthlyBudget`) | — | Lists `total_committed`, `total_discretionary_limit` as aggregate fields | Contract: totals computed on read, no columns; doc sync in B0 |
| 4 | `backend/migrations/20260616000014_*` | No `created_by` column on `budget_monthly_budgets` | `BudgetDraftCreated.created_by` | Event field comes from the caller (or scheduler); decide whether to store it |
| 5 | `documentation/domain/ubiquitous-language.md` §2.1, §2.2 | — | TDS uses "Average Monthly Income"; `DebtServiceCost` sums linked `RecurringPayment.amount`; glossary says linked obligations count 0 until Sprint 5 | Contract uses budget `total_income_expected` and monthly shares; glossary sync in B0 |
| 6 | `documentation/domain/bounded-contexts.md` | — | `alert_threshold_percent: i16` (1..=100), `order_index: i16` | Matches migration; negative `order_index` not constrained (Q7) |
