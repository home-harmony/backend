# Backend (Rust) Rules

> Applies to all Rust crates in `backend/` (`domain`, `infrastructure`, `api`, `lambdas/*`).

---

## 1. Hexagonal Crate Boundaries, Deep Modules & Ports

- **Pure Domain (`domain/`)**: Zero SQL (`sqlx`), HTTP (`axum`), filesystem, or AWS SDK dependencies.
- **Bounded-Context Modules in `domain/` (ADR-0023)**: `shared_kernel`, `family`, `accounts`, `ledger` (future contexts follow the same shape: entities, `value_objects/`, `ports.rs`). Dependency rule, enforced by `domain/tests/module_boundaries.rs`: `shared_kernel` → none; `family` → kernel; `accounts` → kernel; `ledger` → kernel + `accounts`. Contexts never import each other's internals sideways; a port a context needs from another is owned by the *consumer* (e.g. `ledger::AccountAccess`) or by the producer of the data (e.g. `accounts::LedgerMovement`). Import from the context root (`domain::family::Family`), not legacy `domain::{entities,value_objects,ports}` (removed). `DomainEvent` wire format is pinned by `domain/tests/event_wire_format.rs`.
- **Deep Modules & Deletion Test**: Prefer deep modules that hide genuine complexity behind narrow interfaces. Avoid shallow pass-through wrappers whose complexity disappears if deleted.
- **Port Placement & Static Dispatch (RPITIT)**:
  - Declare repository/service port traits in `domain/` using native async RPITIT (`fn find(...) -> impl Future<Output = ...> + Send`).
  - Inject dependencies via generic type parameters (static dispatch) rather than `Arc<dyn Trait>` where possible; keep domain ports `Send + Sync` (free of `'static`), and require `'static` only on Axum HTTP state/application service traits.
- **Anti-Corruption Layer (ACL)**: Wire DTOs and DB row structs live in `api/` and `infrastructure/`; translate across layer boundaries explicitly.
- **Concurrency**: `tokio::spawn` and background tasks belong exclusively in `infrastructure/` or `lambdas/*`, never in `domain/`.

---

## 2. Type Safety & Value Objects

- **Mandatory `nutype` / Typed IDs**: Every domain identifier (`FamilyId`, `MemberId`, `TransactionId`) and constrained value object (`CurrencyCode`, `FamilyName`, `MemberDisplayName`, `Email`, `Relationship`, `InviteTtl`) must use `nutype` or strongly-typed UUID newtypes (`try_new`). Never pass raw `String`, `Uuid`, or `i64` in domain signatures.
- **Exact Money**: Monetary values must always use `rust_decimal::Decimal` (`PositiveMoney > 0` and `SignedMoney` today; unified in Sprint 4 B0 into generic `Money<S>` with `SignedMoney = Money<AnySign>`, `NonNegativeMoney = Money<NonNegative>` for `>= 0`, and `PositiveMoney = Money<Positive>` for `> 0`). **`f32` and `f64` are strictly banned.**
- **Wire DTO Conventions ([ADR-0025](../../../documentation/decisions/0025-api-contract-and-typescript-dto-conventions.md), rules 1–13)**: snake_case field names; money as `{ amount: "<decimal string>", currency }`; `…_at` = RFC 3339 UTC timestamp, `…_date` = `YYYY-MM-DD`; lowercase snake_case enum values (extensible: adding one is non-breaking); responses serialize every key (`Option::None` → `null`, never `skip_serializing_if` on response DTOs; empty lists `[]`); request DTOs use `#[serde(deny_unknown_fields)]`; new booleans start with `is_` / `has_` / `can_`.
- **Deterministic Collections**: Add `indexmap::{IndexMap, IndexSet}` when insertion-order maps/sets are needed, or use `BTreeMap`/`BTreeSet` when deterministic sorted order is required.

---

## 3. Strict Prohibitions & Anti-Patterns

- **Zero `unsafe` and Zero `.unwrap()` / `.expect()` in Production Code**: `Cargo.toml` enforces `unsafe_code = "forbid"`, `unwrap_used = "deny"`, and `expect_used = "deny"`; propagate errors using `?` and `thiserror`. Both `.unwrap()` and `.expect("reason")` are allowed inside `#[test]` / `#[cfg(test)]` per `clippy.toml` (helpers outside `#[test]` in `tests/*.rs` should return `Result`).
- **No `Deref` Polymorphism**: Never implement `Deref` to simulate inheritance.
- **No Unjustified `.clone()`**: Do not call `.clone()` merely to silence the borrow checker; prefer borrowed slices (`&str`, `&[T]`) or moving owned values.
- **No `#![deny(warnings)]` in Crates**: Enforce zero warnings via `cargo clippy --workspace --all-targets -- -D warnings`.

---

## 4. Clean Code Metrics (SRP / SLAP) & Newspaper File Layout

- **Function Metrics**:
  - Target: **10–30 lines** per function (hard ceiling: **40 lines**).
  - Max nesting depth: **2 levels**. Use guard clauses (`?`, `let ... else { return ... }`) to fail fast at the top.
- **Single Level of Abstraction (SLAP)**: High-level orchestrators coordinate workflow steps; private worker helpers handle low-level parsing, loops, or SQL mapping.
- **Newspaper File Ordering** (top-to-bottom in every `.rs` file):
  1. **Imports**: `std` $\rightarrow$ external crates $\rightarrow$ workspace crates (`domain`, `crate::...`)
  2. **Types**: Constants, statics, type aliases, structs, enums
  3. **Implementations**: Inherent `impl`s first, trait `impl`s second
  4. **Functions**: Public entry points/orchestrators first, followed top-down by private leaf helpers
  5. **Tests**: `#[cfg(test)] mod tests { ... }` at the bottom

---

## 5. Testing Boundaries

- **Spec-Backed Tests (`<crate>/tests/*.rs`)**: Observable behavior tests derived from `Approved` rules in `backend/specs/` live in integration test targets (public API + test fakes only).
- **Private Unit Tests (`#[cfg(test)] mod tests`)**: Reserved for private internal helpers or algorithms with no public surface.
- **Zero Infrastructure Bleed in `domain`**: `domain/tests/` must never import `sqlx`, `axum`, or live DB pools.
