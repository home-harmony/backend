# Behavior Specifications Index

Declarative behavior specifications serving as the single source of truth for human-approved behavior and blind AI test generation (see [ADR-0019](../../documentation/decisions/0019-declarative-test-specifications.md)).

- **Operational Guidelines**: [`GUIDELINES.md`](./GUIDELINES.md)
- **Specification Template**: [`TEMPLATE.md`](./TEMPLATE.md)
- **Worked Examples**: [`examples.md`](./examples.md)
- **Agent Skill**: [`spec-driven-dev`](../../documentation/.ai/skills/spec-driven-dev/SKILL.md)

---

## Prefix Registry

Prefixes are 2–4 uppercase ASCII letters, globally unique across all specifications, and never reused.

| Prefix | Domain / Component | Layer | Format | Spec Document | Test Target (`backend/`) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `VO` | Value Objects (`SignedMoney`, `PositiveMoney`, `CurrencyCode`, etc.) | `domain` | `P` (Property) | [`domain/value-objects.md`](./domain/value-objects.md) | `domain/tests/vo_value_objects.rs` |
| `FM` | Family Workspace & RBAC Role Permissions | `domain` | `T` (Table) | [`domain/family-rbac.md`](./domain/family-rbac.md) | `domain/tests/fm_family_rbac.rs` |
| `AC` | Payment Accounts, Derived Balances & Snapshots | `domain` | `T` (Table) | [`domain/payment-accounts.md`](./domain/payment-accounts.md) | `domain/tests/ac_payment_accounts.rs` |
| `LD` | Ledger Categories, Transactions, FX & Amendments | `domain` | `T` (Table) | [`domain/ledger-immutability.md`](./domain/ledger-immutability.md) | `domain/tests/ld_ledger_immutability.rs` |
| `LN` | Loans, Loan Kinds, Payment Splits & Payoff Engine *(Sprint 4)* | `domain` | `T` / `P` | [`domain/loan-repayment.md`](./domain/loan-repayment.md) | `domain/tests/ln_loan_repayment.rs` (+ `infrastructure/tests`, `lambdas/debt_planner_service/tests` for Layer 2a/2b rules) |
| `FX` | Exchange Rates: Providers, Storage & Lookup *(Sprint 5)* | `domain` | `T` (Table) | [`domain/exchange-rates.md`](./domain/exchange-rates.md) | `domain/tests/fx_exchange_rates.rs` (+ `infrastructure/tests`, `lambdas/{ledger_service,exchange_rate_fetcher}/tests` for Layer 2a/2b rules) |
| `RC` | Recurring Payments: Schedules, Records & Loan-Bound Insurance *(Sprint 6)* | `domain` | `T` (Table) | [`domain/recurring-payments.md`](./domain/recurring-payments.md) | `domain/tests/rc_recurring_payments.rs` (+ `infrastructure/tests`, `lambdas/recurring_service/tests` for Layer 2a/2b rules) |
| `BG` | Monthly Budget Draft & Owner Approval *(Sprint 6)* | `api` | `U` (Use Case) | [`api/budget-approval.md`](./api/budget-approval.md) | `api/tests/bg_budget_approval.rs` (+ `domain/tests`, `lambdas/budget_service/tests` where the rule says so) |
| `SG` | Savings Goals & Contributions *(Sprint 6)* | `domain` | `T` (Table) | [`domain/savings-goals.md`](./domain/savings-goals.md) | `domain/tests/sg_savings_goals.rs` (+ `infrastructure/tests`, `lambdas/planning_service/tests` for Layer 2a/2b rules) |
| `AU` | Cognito JWT & `X-Family-Id` Isolation | `api` | `U` (Use Case) | [`api/multi-family-auth.md`](./api/multi-family-auth.md) | `api/tests/au_multi_family_auth.rs` |
| `IDP` | Cognito `PreSignUp` & Google Account Linking | `api` | `T` (Table) | [`api/cognito-account-linking.md`](./api/cognito-account-linking.md) | `lambdas/cognito_pre_signup/tests/idp_account_linking.rs` |

---

## Error and Event Naming Convention

*(Accepted by the human 2026-12-14, `S6-P0-4` A; ADR-0023 amendment 2026-12-14.)*

Since Sprint 6 B0 each bounded context owns its error and event enums (`FamilyError`, `AccountsError`, `LedgerError`, `DebtError`, `FxError`, `RecurringError`, `BudgetError`, `PlanningError`; `FamilyEvent`, `AccountsEvent`, `LedgerEvent`, `DebtEvent`, …). The crate-root `DomainError` keeps the variants shared across contexts (money and currency, `AccountNotFound` / `AccountDeleted`, `CategoryNotFound` / `CategoryDeleted` / `CategoryKindMismatch`, `SameAccountTransfer`, `IdempotencyConflict`, `InsufficientRole`, `InvariantViolation`, `Internal`, …) and wraps each context enum in one variant (`DomainError::Debt(DebtError)`, …); the root `DomainEvent` wraps the context event enums the same way.

In a rule, `DomainError::X` and `DomainEvent::X` name the variant `X` wherever it now lives: `DomainError::LoanDeleted { loan_id }` means `DomainError::Debt(DebtError::LoanDeleted { loan_id })`. The variant's fields, its API code and status, and the event's JSON are unchanged by the split, so a rule written before it keeps its meaning and its test asserts the nested form.

---

## Automated Traceability & Governance Gate

Run from `backend/`:
```bash
cargo test -p domain --test spec_traceability
```

Because `backend/specs/` lives directly inside the `backend` repository, CI runs this gate self-contained with zero cross-repo dependencies and enforces four checks:
1. **Valid Metadata**: Every rule in `specs/domain/` and `specs/api/` has a unique `<PREFIX>-<NN>` ID, a valid `Status` (`Draft`, `Approved`, `Deprecated`), and a valid `Origin` (`human`, `observed`, `adr:...`, `doc:...`).
2. **Block Premature Tests**: Any test referencing a `Draft` or `Deprecated` rule fails CI immediately (`only 'Approved' rules may have spec tests`).
3. **Block Unconfirmed Approvals**: Any `Approved` rule that still carries `Origin: observed` or is still referenced under `## Open Questions` fails CI immediately.
4. **1:1 Test Coverage**: Every `Approved` rule ID is referenced in `backend/{domain,infrastructure,api,lambdas/*}/tests/*.rs`, and every test rule ID exists in `backend/specs/`.
