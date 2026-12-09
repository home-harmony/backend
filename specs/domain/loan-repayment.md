# LN — Loans, Loan Kinds, Loan Payments & Payoff Engine

- **Prefix**: `LN`
- **Layer**: `domain`
- **Unit under test**: `domain::debt::{LoanKind, Loan, LoanPayment, LoanStatus}`, `domain::debt::repayment::{RepaymentPlanCalculator, Strategy, PlanSummary}`; rules marked **(2a)** run against PG16 (`infrastructure/tests`), rules marked **(2b)** against `lambdas/debt_planner_service` via Axum `oneshot()`
- **Test seam**: `Layer 1 (Pure Domain)` unless the rule is marked (2a) or (2b)
- **Format**: `T` (Case Table) for entity rules; `P` (Property) for engine invariants `LN-41..43`
- **Test target**: `domain/tests/ln_loan_repayment.rs` (Layer 1); `infrastructure/tests/` and `lambdas/debt_planner_service/tests/` for (2a)/(2b)
- **Sources**: [ADR-0007](../../../documentation/decisions/0007-loan-kind-dictionary.md), [ADR-0008](../../../documentation/decisions/0008-loan-payment-child-entity.md), [ADR-0009](../../../documentation/decisions/0009-event-driven-loan-payment-ledger.md) (all revised 2026-12-04), [`sprint_4_plan.md`](../../../documentation/roadmap/sprint-4/sprint_4_plan.md) §4 (`S4-P0-3` – `S4-P0-17`, decided 2026-12-04)
- **Slices**: B1 `LN-01..05` · B2 `LN-06..12` · B3 `LN-13..20`, `LN-46..47` · B4 `LN-21`, `LN-48` · B6 (stretch) `LN-28..31` · B7 `LN-32..43` · B8 `LN-44..45`. **`LN-22..27` are reserved for Sprint 5** (credit-card linking, `S4-P0-2`/`-10`/`-18`) and intentionally not written.

> `LN-01..21` and `LN-46..48` (Slices B1–B4) are `Approved`. Remaining rules (`B6` stretch, `B7`, `B8`) stay `Draft` until their slice starts, so `spec_traceability` stays green.

---

## Vocabulary

| Term | Meaning / API Symbol | Concrete Representation |
| :--- | :--- | :--- |
| `LoanKind` | `domain::debt::LoanKind` | `LoanKindId` (UUID v4), `family_id: Option<FamilyId>` (`None` = system), `code: String`, `name: LoanKindName`, `is_system: bool`, `sort_order`, `deleted_at` |
| System kind codes | Seeded by `infrastructure::db::seed` (deterministic RFC 9562 v4 `Uuid::from_u128` ids validated via `LoanKindId::try_from_uuid`) | `mortgage`, `car_loan`, `personal_loan`, `credit_card`, `student_loan`, `medical_debt`, `payday_loan`, `heloc`, `business_loan`, `family_loan`, `other` (11) |
| `Loan` | `domain::debt::Loan` (aggregate root) | `LoanId` (UUID v4), `FamilyId`, `name: LoanName`, `lender: Option<LenderName>`, `loan_kind_id`, `principal: PositiveMoney`, `current_balance: NonNegativeMoney` (`PositiveMoney` at registration), `rate: AnnualInterestRate`, `monthly_payment: PositiveMoney`, `next_payment_date: NaiveDate`, `payment_due_day: u8` (`1..=31`, derived from `next_payment_date.day()` on register and when `next_payment_date` changes via `PUT`), `opened_at: NaiveDate`, `expected_payoff_date: Option<NaiveDate>`, `status: LoanStatus`, `deleted_at` |
| `LoanStatus` | `domain::debt::LoanStatus` | `Active`, `Paused`, `PaidOff` |
| `LoanPayment` | `domain::debt::LoanPayment` (child of `Loan`) | `LoanPaymentId` (UUID v7), `source_account_id: AccountId`, `recorded_by: MemberId`, `paid_at: NaiveDate`, `amount: PositiveMoney`, `principal_portion: NonNegativeMoney`, `interest_portion: NonNegativeMoney`, `remaining_balance: NonNegativeMoney`, `prev_next_payment_date: NaiveDate`, `linked_transaction_id: Option<TransactionId>`, `idempotency_key: Uuid`, `created_at`, `reversed_at`, `reversed_by`, `reversal_transaction_id` |
| Payer account | `ledger::AccountAccess` (via `ledger::AccountAccessReader`) | `account_id`, `owner_member_id`, `kind`, `currency`, `is_deleted` |
| Ledger rights check | `domain::ledger::authorize_account_recording(actor: FamilyActor, account: &AccountAccess)` (`LD-12` / `LD-21`) | Caller may record on the account iff `actor.can(RecordAnyTransaction)`, or `actor.can(RecordOwnTransactions)` and `actor.is_member(account.owner_member_id)` |
| `Strategy` | `domain::debt::repayment::Strategy` | `Avalanche`, `Snowball` |
| `PlanLoanInput` | engine input per loan | `loan_id`, `balance: NonNegativeMoney`, `rate: AnnualInterestRate`, `minimum: NonNegativeMoney` (= `DebtServiceCost`), `status` — all in the plan currency |
| `DebtServiceCost` | `monthly_payment + Σ linked obligations` | `LinkedObligationsReader` returns `0` in Sprint 4 |
| `SnowflakePool` | per-month extra money | `extra_budget` + minimums of loans already paid off |
| `PlanResult` | engine output | per-month `MonthlyProjection` (per-loan balance, interest, payment), per-loan `LoanPayoffSummary` (`payoff_month: Option<YearMonth>`, `total_interest`, `negative_amortization: bool`), `PlanSummary` (`months`, `total_interest`, `payoff_month`) |
| `DomainEvent` (Debt) | `domain::events::DomainEvent` | `LoanKindCreated`, `LoanRegistered`, `LoanPaymentRecorded`, `LoanPaidOff`, `LoanPaymentLedgerized`, `LoanPaymentReversed`, `LoanPaymentReversalLedgerized` |
| `DomainError` (Debt, planned) | `domain::errors::DomainError` | `CannotModifySystemLoanKind`, `LoanKindNotFound`, `LoanKindDeleted`, `LoanNotFound`, `LoanDeleted`, `LoanPaymentNotFound`, `LoanNotActive`, `InvalidStatusTransition`, `LoanOverpayment`, `PaymentNotLatest`, `PaymentAlreadyReversed`, `PlanHorizonExceeded`, `ExchangeRateUnavailable`, `InvalidLoanName`, `InvalidLenderName`, `InvalidLoanKindName`, `InvalidInterestRate`, `NegativeAmount`; existing: `InvalidPaymentSplit`, `NonPositiveAmount`, `CurrencyMismatch`, `AccountNotFound`, `AccountDeleted`, `InsufficientRole`, `IdempotencyConflict` |

---

## Rules

### Loan kinds (slice B1)

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `LN-01` | `Approved` | `adr:0007` | **(2a)** Empty `debt_loan_kinds` table | Run the seeder twice | After each run exactly the 11 system kinds exist, each with its fixed RFC 9562 UUID v4 id (`LoanKindId::try_from_uuid` succeeds), `family_id IS NULL`, `is_system = true`; the second run inserts 0 rows |
| `LN-02` | `Approved` | `adr:0007` | **(2a)** System kinds seeded; family `F1` has active custom kind `K1` and soft-deleted custom kind `K2`; family `F2` has none | List kinds for `F1`; list kinds for `F2` | `F1` gets the 11 system kinds + `K1` (not `K2`); `F2` gets the 11 system kinds only |
| `LN-03` | `Approved` | `adr:0007` | System `LoanKind` (`is_system == true`) | `rename_at(actor, new_name, now)` or `soft_delete_at(actor, now)` | `Err(DomainError::CannotModifySystemLoanKind { loan_kind_id })`; kind unchanged |
| `LN-04` | `Approved` | `adr:0007` | Family `F`, `actor` with `ManageLoans`, `name = "Credit Prima Casa"` | `LoanKind::create_custom_at(F, actor, name, now)` | `Ok`; `family_id == Some(F)`, `is_system == false`, `code` matches `^custom_[0-9a-f]{12}$`, `deleted_at == None`; emits `[LoanKindCreated { family_id: F, loan_kind_id, code, name, occurred_at: now }]` *(non-`ManageLoans` `actor` -> `Err(DomainError::InsufficientRole)`)* |
| `LN-05` | `Approved` | `adr:0007` | Active custom kind `K` referenced by loan `L`, `actor` with `ManageLoans` | `K.soft_delete_at(actor, now)`, then (a) read `L`, (b) register a new loan with `K`, (c) `K.rename_at(actor, ..)` | `K.deleted_at == Some(now)`, 0 events; (a) `L` keeps `loan_kind_id == K`; (b) `Err(DomainError::LoanKindDeleted { loan_kind_id: K })`; (c) `Err(DomainError::LoanKindDeleted { .. })` |

### Loan registry (slice B2)

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `LN-06` | `Approved` | `adr:0008` | Family `F`, `actor` with `ManageLoans`, active kind `K`, `principal = 10000.00 EUR`, `current_balance = 7500.00 EUR` (or `10500.00 EUR` > `principal`, e.g. capitalized interest/penalties), `monthly_payment = 250.00 EUR`, rate `24.99 %`, `next_payment_date = 2026-12-15`, `opened_at = 2025-03-01` | `Loan::register_at(params, &K, now)` | `Ok`; `status == Active`, `LoanId` is UUID v4, `payment_due_day == 15`, fields stored as given (`current_balance > principal` is allowed); emits `[LoanRegistered { family_id, loan_id, name, loan_kind_id, principal, occurred_at: now }]`. With `current_balance` or `monthly_payment` in `MDL` instead: `Err(DomainError::CurrencyMismatch { expected: EUR, actual: MDL })`. At registration `current_balance` must be `PositiveMoney` (`> 0`: `0.00` or negative is rejected with `Err(DomainError::NonPositiveAmount { .. })`) |
| `LN-07` | `Approved` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Active loan `L` (`principal = 10000.00 EUR`, `opened_at = 2025-03-01`), `actor` with `ManageLoans` | `L.update_at(changes, &K, now)` with new `name`, `lender`, `loan_kind_id`, rate, `monthly_payment = 300.00 EUR`, `next_payment_date`, `expected_payoff_date` | `Ok(vec![])` (0 events); the changed fields are updated; `principal`, currency, `opened_at`, `current_balance` unchanged. `monthly_payment = 300.00 USD` → `Err(DomainError::CurrencyMismatch { .. })` |
| `LN-08` | `Approved` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Loan in status `from` | `L.update_at` with `status = to` | `Active → Paused` and `Paused → Active`: `Ok`, 0 events. `Active/Paused → PaidOff` and `PaidOff → Active/Paused`: `Err(DomainError::InvalidStatusTransition { from, to })`, status unchanged |
| `LN-09` | `Approved` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | **(2b)** Owner, valid loan body | `POST /loans` or `PUT /loans/{id}` with an extra field `linked_account_id` | `400` (unknown field); nothing stored. Linking arrives in Sprint 5 (`LN-22..27`) |
| `LN-10` | `Approved` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Active loan `L`, `actor` with `ManageLoans` | `L.soft_delete_at(actor, now)`, then `L.update_at(..)` or `L.soft_delete_at(..)` | First call: `deleted_at == Some(now)`, 0 events. Every later lifecycle call (`update_at`, `soft_delete_at`): `Err(DomainError::LoanDeleted { loan_id })` |
| `LN-11` | `Approved` | `adr:0007` | Kind `K2` belongs to family `F2`; caller's family `F1` | `Loan::register_at(params, &K2, now)` or `update_at(changes, &K2, now)` | `Err(DomainError::LoanKindNotFound { loan_kind_id })` |
| `LN-12` | `Approved` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | **(2a)** Family `F1` has active loan `L1` and soft-deleted loan `L2`; family `F2` has loan `L3` | `LoanRepository` list and find for `F1` | List returns `[L1]`; find `L2` returns the loan with `deleted_at` set (so the API can answer `410`); find `L3` with `F1` returns `None` |

### Loan payments — debt side (slice B3)

All rows: active loan `L` (`current_balance = 1000.00 EUR`, rate `12 %`, `next_payment_date = 2026-12-15`), payer account `A` (`EUR`, active, owned by caller `M1`), caller `M1` with `Role::Member`, unless stated otherwise.

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `LN-13` | `Approved` | `adr:0008` | Defaults | `record_payment_at` with `amount = 500.00`, `principal = 400.00`, `interest = 99.99` (sum `499.99`); and with `principal = 400.00`, `interest = 100.01` | `Err(DomainError::InvalidPaymentSplit { principal, interest, total })` in both cases; `L` unchanged, no payment created. `400.00 + 100.00` succeeds |
| `LN-14` | `Approved` | `adr:0008` | Defaults | `amount = 1010.01`, `principal = 1000.01`, `interest = 10.00` | `Err(DomainError::LoanOverpayment { principal: 1000.01, balance: 1000.00 })`. `principal = 1000.00` succeeds (`LN-17`) |
| `LN-15` | `Approved` | `adr:0009` | (a) payment `amount` in `USD`; (b) `principal_portion` or `interest_portion` in `USD`; (c) payer account `A` in `MDL` | `record_payment_at` | `Err(DomainError::CurrencyMismatch { expected: EUR, actual })` in all three cases (cross-currency loan payments are Sprint 5) |
| `LN-16` | `Approved` | `adr:0008` | Defaults | `record_payment_at(A, M1, paid_at = 2026-12-10, amount = 250.00, principal = 240.00, interest = 10.00, key K, now)` | `L.current_balance == 760.00 EUR`; new `LoanPayment` with UUID v7 id, `remaining_balance == 760.00`, `source_account_id == A`, `recorded_by == M1`, `linked_transaction_id == None`, `created_at == now`; emits exactly `[LoanPaymentRecorded { family_id, loan_id, loan_name: L.name().clone(), payment_id, recorded_by: M1, source_account_id: A, destination_account_id: None, paid_at, amount, principal_portion, interest_portion, remaining_balance, occurred_at: now }]` |
| `LN-17` | `Approved` | `adr:0008` | Defaults | `amount = 1010.00`, `principal = 1000.00`, `interest = 10.00` | `current_balance == 0.00 EUR`, `status == PaidOff`; emits `[LoanPaymentRecorded { .. }, LoanPaidOff { family_id, loan_id, occurred_at: now }]` in this order |
| `LN-18` | `Approved` | `adr:0008` | `next_payment_date = 2026-12-15` (`payment_due_day = 15`) | Payment with `paid_at` = (a) `2026-12-10` or `2026-12-14` (early), (b) `2026-12-15`, (c) `2027-02-20`; plus month-end sequence starting `2027-01-31` (`payment_due_day = 31`) vs `2027-01-28` (`payment_due_day = 28`) | `prev_next_payment_date == 2026-12-15` in (a)–(c); `next_payment_date` becomes (a) `2026-12-15` (unchanged), (b) `2027-01-15`, (c) `2027-03-15` (advance one month at a time while `next_payment_date <= paid_at`, resolving each month's day to `min(payment_due_day, last_day_of(target_month))`). With `payment_due_day = 31`, consecutive on-time payments yield `2027-01-31 → 2027-02-28 → 2027-03-31 → 2027-04-30 → 2027-05-31` (and `2028-02-29 → 2028-03-31`); with `payment_due_day = 28`, `2027-01-28 → 2027-02-28 → 2027-03-28` |
| `LN-19` | `Approved` | `adr:0008` | Loan `status` = `Paused` or `PaidOff`; or loan soft-deleted | `record_payment_at` | `Paused` / `PaidOff` → `Err(DomainError::LoanNotActive { loan_id, status })`; deleted → `Err(DomainError::LoanDeleted { loan_id })` |
| `LN-20` | `Approved` | `adr:0009` | Auth checks (`ViewLoans` + `ledger::authorize_account_recording(actor, account)`) run before loan/account state checks: (a) active `Member`/`Owner`, payer account `A` soft-deleted; (b) `Guest([ViewLoans, RecordAnyTransaction])`, active `A` owned by `M2`; (c) `Guest([ViewLoans, RecordOwnTransactions])` on own active `A` vs. `M2`'s `A`; (d) `Guest([ViewLoans])`, `Guest([RecordAnyTransaction])` (without `ViewLoans`), or `Child` (even on own `A`); (e) `Member` on `M2`'s active `A` | `record_payment_at` | (a) `Err(DomainError::AccountDeleted { account_id })`; (b) `Ok`; (c) own `A` → `Ok`, `M2`'s `A` → `Err(DomainError::InsufficientRole { role: Role::Guest })`; (d) `Err(DomainError::InsufficientRole { role })` in all three cases (even if loan is deleted); (e) `Ok` (`RecordAnyTransaction`) |
| `LN-46` | `Approved` | `adr:0008` | Loan balance `1000.00 EUR`, rate `12 %` (monthly interest `round_half_even(1000.00 * 0.12 / 12, 2) = 10.00 EUR`) | `L.suggested_split(amount)` with `amount` = `250.00`, `10.00`, `5.00`, `1100.00 EUR`; and `amount = 100.00 USD` | `250.00` → `(principal 240.00, interest 10.00)`; `10.00` → `(0.00, 10.00)`; `5.00` → `(0.00, 5.00)`; `1100.00` → `(1000.00, 10.00)` and `excess = 90.00` (split never exceeds `balance + interest`); `100.00 USD` → `Err(DomainError::CurrencyMismatch { expected: EUR, actual: USD })`. On `GET /loans/{id}`, `suggested_next_payment` is `null` when `status == PaidOff` (or balance `0`) and caps `amount` at `principal_portion + interest_portion` when `monthly_payment > balance + interest` |
| `LN-47` | `Approved` | `adr:0009` | **(2b)** Payment committed under `(family_id, K)` by `M1` on loan `L1` | Replay `POST /loans/{id}/payments` with key `K` and (a) identical body on `L1` by `M1`; (b) a different amount on `L1`; (c) identical body on `L1` by `M2`; (d) same key `K` against a different loan `L2` in the same family | (a) `200` with the original payment, no new event; (b), (c), and (d) `409 IDEMPOTENCY_CONFLICT`; balances unchanged after all replays |

### Ledgerization and reconciliation (slice B4)

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `LN-21` | `Approved` | `adr:0009` | **(2a)** Payments: `P1` unlinked, created 11 min ago; `P2` unlinked, created 5 min ago; `P3` linked, created 1 h ago; `P4` unlinked and reversed, created 11 min ago | Run the reconciliation sweep at `now` | Republishes `LoanPaymentRecorded` for `P1` and `P4` only (a reversed payment still needs its ledger row before the reversal can be ledgerized); `P2`, `P3` untouched; reports `P1`, `P4` as pending; payments pending > 1 h are counted in the stale-pending metric |
| `LN-48` | `Approved` | `adr:0009` | **(2a)** Payment `P` with `linked_transaction_id IS NULL` | `debt_events` handles `LoanPaymentLedgerized { payment_id: P, transaction_id: T1 }`, then again with `T1`, then with `T2` | `linked_transaction_id == T1` after the first message and stays `T1`; every message is acknowledged; payment `ledger_status` becomes `"ledgerized"` |

### Payment reversal (slice B6, stretch)

All rows: loan `L` with non-reversed payments `P1` (older) and `P2` (latest, `principal = 240.00`, `prev_next_payment_date = 2026-12-15`); after `P2`, `current_balance = 760.00 EUR`, `next_payment_date = 2027-01-15`.

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `LN-28` | `Draft` | `adr:0008` | Defaults, caller `M1` with ledger rights on `P2`'s payer account | `L.reverse_latest_payment_at(P2, M1, now)` | `current_balance == 1000.00 EUR`, `next_payment_date == 2026-12-15`, `P2.reversed_at == Some(now)`, `P2.reversed_by == Some(M1)`; emits `[LoanPaymentReversed { family_id, loan_id, payment_id: P2, source_account_id, amount, principal_portion, reversed_by: M1, occurred_at: now }]`; `P1` becomes the latest non-reversed payment |
| `LN-29` | `Draft` | `adr:0008` | Defaults; then `P2` already reversed | `reverse_latest_payment_at(P1, ..)` while `P2` is not reversed; then `reverse_latest_payment_at(P2, ..)` after `P2` was reversed | `Err(DomainError::PaymentNotLatest { payment_id: P1 })`; `Err(DomainError::PaymentAlreadyReversed { payment_id: P2 })`; state unchanged |
| `LN-30` | `Draft` | `adr:0008` | `P2` paid the loan off (`status == PaidOff`, balance `0.00`); separately, a `Paused` loan; separately, a soft-deleted loan | `reverse_latest_payment_at(P2, ..)` | `PaidOff` loan: `status == Active`, balance restored, events `[LoanPaymentReversed]` only. `Paused` loan: reversal succeeds, status stays `Paused`. Deleted loan: `Err(DomainError::LoanDeleted { loan_id })` |
| `LN-31` | `Draft` | `adr:0009` | **(2a)** `P2` reversed 11 min ago, `reversal_transaction_id IS NULL`, `P2.linked_transaction_id` set | Sweep run; then `debt_events` handles `LoanPaymentReversalLedgerized { family_id, payment_id: P2, reversal_transaction_id: R, .. }` twice | Sweep republishes `LoanPaymentReversed` for `P2`; after the first message `reversal_transaction_id == R`, the second changes nothing; both acknowledged |

### Payoff engine (slice B7)

All rows use plan currency `EUR`, `extra_budget = 0.00` unless stated. "Minimum" = `DebtServiceCost` (`monthly_payment` in Sprint 4).

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `LN-32` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | One loan, balance `b`, annual rate `r` | `simulate` month 1 interest | `interest = round_half_even(b × r / 12, 2)`: `1000.00`, `18 %` → `15.00`; `333.33`, `10 %` → `2.78`; `1.00`, `6 %` → `0.00` (`0.005`); `3.00`, `6 %` → `0.02` (`0.015`) |
| `LN-33` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | One loan, balance `100.00`, rate `12 %`, minimum `250.00` | `simulate`, any strategy | Month 1 payment `101.00` (capped at `balance + interest`), balance `0.00`, `payoff_month` = month 1. The unspent `149.00` goes to the next target loan in the same month if there is one (`LN-36`); with a single loan it is unused |
| `LN-34` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Loans `A` (`20 %`, `5000.00`), `B` (`20 %`, `2000.00`), `C` (`25 %`, `9000.00`), `D` (`20 %`, `2000.00`, `loan_id` greater than `B`) | Avalanche target order | `C, B, D, A` (rate desc, then balance asc, then `loan_id` asc) |
| `LN-35` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Same loans as `LN-34` | Snowball target order | `B, D, A, C` (balance asc, then rate desc, then `loan_id` asc), fixed from the balances at plan start (see Open Questions) |
| `LN-36` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | `A` (`0 %`, `250.00`, min `100.00`), `B` (`0 %`, `1000.00`, min `100.00`), `extra_budget = 100.00`; target `A` first (both strategies) | `simulate` | Month 1: `A` gets `200.00` (min + pool) → `50.00`; `B` gets `100.00` → `900.00`. Month 2: `A` needs `50.00`; the unspent `50.00` of its minimum and the `100.00` pool go to `B` in the same month → `B` pays `250.00` → `650.00`. From month 3 the pool is `extra_budget` + `A`'s freed minimum (`200.00`): `B` pays `300.00` → `350.00`, month 4 → `50.00`, month 5 pays `50.00` → `0.00`. `A` pays off in month 2, `B` in month 5 |
| `LN-37` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Any portfolio, `extra_budget = 200.00` | `simulate` | Result contains a baseline run with minimums only, no extra budget and no rollover; `interest_saved == baseline.total_interest − strategy.total_interest` and `months_saved == baseline.months − strategy.months` |
| `LN-38` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | (a) one loan `10000.00`, `36 %` (interest `300.00`), min `100.00`, `extra_budget = 0.00`; (b) that loan plus a `0 %` loan `100.00` with min `50.00` | `simulate` with a 600-month cap | (a) `Err(DomainError::PlanHorizonExceeded { months: 600 })`; (b) `Ok`: the small loan has `payoff_month` = month 2; the big loan (min `100.00` + freed `50.00` < interest) has `payoff_month == None` and is listed as unpaid at month 600 |
| `LN-39` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Loan balance `10000.00`, `36 %` (interest `300.00`), minimum `250.00`; `extra_budget = 0.00`; then `extra_budget = 100.00` with this loan as target | `simulate` | With `0.00`: `negative_amortization == true` for that loan. With `100.00`: `false` (payment `350.00 > 300.00`) |
| `LN-40` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Loans `Active`, `Paused`, `PaidOff` (balance `0.00`), soft-deleted | Plan input building + `simulate` | Only the `Active` loan appears in the result; `Paused`, `PaidOff` and deleted loans are excluded and listed in `excluded_loans` with their status |

### LN-41 — Engine balances never go negative and payments never exceed balance plus interest
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-4/sprint_4_plan.md`
- **For all**: 1..=6 `Active` loans with balances `0.01..=1_000_000.00`, rates `0 %..=999.9999 %`, minimums `0.01..=50_000.00`, `extra_budget` `0.00..=50_000.00`, both strategies.
- **Then**: in every `MonthlyProjection`, every loan balance is `≥ 0.00`, and every payment is `≤ balance_before + interest` of that month; once a loan's balance is `0.00` it stays `0.00` with payment `0.00`.
- **Oracle**: Arithmetic check on each emitted month, independent of the engine.
- **Boundary Examples**: balance `0.01` with minimum `50.00` → one payment of `0.01 + interest`; rate `0 %` → interest `0.00` every month.

### LN-42 — Principal paid sums to the starting balance for every paid-off loan
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-4/sprint_4_plan.md`
- **For all**: same input space as `LN-41`.
- **Then**: for each loan with `payoff_month == Some(m)`, `Σ (payment − interest)` over months `1..=m` equals its starting balance exactly; `Σ interest` equals its `total_interest`.
- **Oracle**: Sum of the emitted projection rows.
- **Boundary Examples**: a loan paid off in month 1; a loan paid off in month 600.

### LN-43 — Plans are deterministic and Avalanche never costs more interest than Snowball
- **Status**: `Draft`
- **Origin**: `doc:documentation/roadmap/sprint-4/sprint_4_plan.md`
- **For all**: same input space as `LN-41`, plus any permutation of the input loan list.
- **Then**:
  - `simulate(input)` returns an identical result on repeated calls and for every permutation of the loan list.
  - When both strategies finish within the horizon: `avalanche.total_interest ≤ snowball.total_interest + 0.01 × months × loans` (rounding tolerance, where `months` is the longer of the two runs).
- **Oracle**: Equality of results; comparison of the two totals.
- **Boundary Examples**: all loans with equal rates (orders coincide only when balances tie-break the same way); a single loan (both strategies identical).

### Plan API (slice B8)

| ID | Status | Origin | Given State | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `LN-44` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | **(2b)** Family `home_currency = EUR`, two active `EUR` loans; caller with debt read access (`Guest([ViewLoans])` included) | `POST /loans/repayment-plan/generate` with `strategy = avalanche`, `extra_budget = 200.00 EUR`; then with `extra_budget` in `USD` | First: `200` with the strategy result and the baseline summary; no row written to `debt_repayment_plans`; the same call after a new payment returns a different result. Second: `422 CURRENCY_MISMATCH` |
| `LN-45` | `Draft` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | **(2b)** `home_currency = MDL`; loans in `MDL`, `EUR`, `USD`; a stored `EUR→MDL` rate, no `USD→MDL` rate | `POST /loans/repayment-plan/generate { .. }` | `422 EXCHANGE_RATE_UNAVAILABLE` listing exactly `["USD/MDL"]`. With a `USD→MDL` rate added: `200`, all balances and minimums converted to `MDL` with the latest stored rate |

---

## Open Questions

- `LN-35` — Snowball order fixed from the balances at plan start (classic method, assumed above), or re-sorted every month by current balance?

---

## Findings

| # | Location | Code Says | Doc / Spec Says | Impact |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `domain/src/events/mod.rs` (Sprint 4 TODO comment) | Lists `CreditCardSpendingUpdatedLoanBalance` and the old `LoanPaymentRecorded` fields | `S4-P0-2` (A): no sync event; `LoanPaymentRecorded` gains `loan_name`, `recorded_by`, `destination_account_id`, `paid_at` | Update the comment block in B0 |
| 2 | `LN-21` / `LD-29` | — | A sweep republish of `LoanPaymentRecorded` for an already-ledgerized payment must make the ledger re-send `LoanPaymentLedgerized`; otherwise a payment whose first `LoanPaymentLedgerized` publish was lost stays "pending" forever | Encoded in `LD-29`; aligned in `sprint_4_plan.md` `S4-P0-12` |
| 3 | Rule numbering | — | `LN-46..48` belong to slices B3/B4 but were added after the plan's ranges (`suggested_split`, idempotent replay, link handler) | Plan §4 rule table updated |
