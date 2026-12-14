//! # FamilyLedger — Domain Crate
//!
//! This crate contains **all pure domain logic** for FamilyLedger.
//! It has zero I/O, database, or HTTP dependencies — everything here is
//! unit-testable in isolation.
//!
//! ## Architecture (DDD / Clean Architecture)
//!
//! ```text
//! domain/
//! ├── shared_kernel/  — Ids, generic Money<S> (Signed/NonNegative/Positive), CurrencyCode, Role/FamilyActor, EventPublisher, Updated<T>
//! ├── family/         — Family aggregate, members, invites, family ports
//! ├── accounts/       — PaymentAccount, AccountBalanceSnapshot, account ports
//! ├── ledger/         — Category, Transaction, ledger ports
//! ├── debt/           — Loan kinds, loans, payments, payoff engine, debt ports
//! ├── fx/             — Official exchange rates and the rate-lookup rule
//! ├── recurring/      — Recurring payments, schedules, records (Sprint 6)
//! ├── budget/         — Monthly budgets, envelopes, TDS (Sprint 6)
//! ├── planning/       — Savings goals and contributions (Sprint 6)
//! ├── events/         — Domain events emitted by aggregates
//! ├── errors.rs       — Domain-level error types
//! └── lib.rs          — Public API of the crate
//! ```
//!
//! ## Dependency rule (enforced by `tests/module_boundaries.rs`)
//!
//! `shared_kernel` → nothing; `family` → kernel; `accounts` → kernel;
//! `ledger` → kernel + accounts; `debt` → kernel + accounts + ledger; `fx` → kernel;
//! `recurring` → kernel + accounts + ledger; `budget` → kernel + ledger + recurring + debt;
//! `planning` → kernel + accounts + ledger; `debt::repayment` → kernel only. See ADR-0023.
//!
//! ## Non-Negotiable Rules
//!
//! - Money is **always** [`rust_decimal::Decimal`] — never `f64` or `f32`
//! - All PKs are strongly-typed UUID v4/v7 wrappers from [`shared_kernel::ids`]
//! - Soft-deletes only: `deleted_at: Option<DateTime<Utc>>`
//! - `family_id` is **never** trusted from unverified client payloads — derived from
//!   `X-Family-Id` and verified against active `family_members` membership (ADR-0011)

pub mod accounts;
pub mod budget;
pub mod debt;
pub mod errors;
pub mod events;
pub mod family;
pub mod fx;
pub mod ledger;
pub mod planning;
pub mod recurring;
pub mod shared_kernel;
