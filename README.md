# FamilyLedger Backend — Rust Workspace

Rust multi-crate workspace for the **HomeHarmony** (`FamilyLedger`) backend services.
Structured following Clean Architecture / Domain-Driven Design (DDD).

## Workspace Structure

```
backend/
├── Cargo.toml                  # Workspace definition, shared dependencies & lints
├── clippy.toml                 # Test exemptions for unwrap/expect
├── AGENTS.md                   # Backend Rust & Aurora DSQL entry point
├── .agents/skills.json         # Cross-repo skill registration
├── .ai/                        # Modular rules (backend-rust, aurora-dsql) & backend skills
├── specs/                      # Declarative behavior specifications (ADR-0019)
│   ├── domain/                 # Pure domain specs (VO, FM, AC, LD, LN)
│   └── api/                    # API/handler specs (AU multi-family auth)
├── migrations/                 # Aurora DSQL SQL migration files (one DDL per file, 44 files / 26 async indexes)
├── domain/                     # Pure domain logic — zero I/O dependencies
│   ├── src/
│   │   ├── shared_kernel/      # Typed IDs, generic Money<S> (SignedMoney/NonNegativeMoney/PositiveMoney), CurrencyCode, YearMonth, HexColor, Role/GuestPermission/FamilyMemberCapability, `EventPublisher`, `Updated<T>`
│   │   ├── family/             # Family aggregate, members, invites, VOs & ports (`FamilyRepository`, `MembershipReader`)
│   │   ├── accounts/           # PaymentAccount, AccountBalanceSnapshot, account VOs & ports (`LedgerMovement`, snapshot repos)
│   │   ├── ledger/             # Category, Transaction, ledger VOs & ports (`AccountAccess`, `ExchangeRateReader`, repositories)
│   │   ├── debt/               # LoanKind, Loan, LoanPayment, pure `repayment/` payoff engine, debt VOs & ports
│   │   ├── events/             # Domain events emitted by aggregates (wire format pinned by tests/event_wire_format.rs)
│   │   ├── errors.rs           # Domain error types
│   │   └── lib.rs              # Dependency rule enforced by tests/module_boundaries.rs (ADR-0023)
│   └── tests/
│       ├── event_wire_format.rs    # Golden JSON for every DomainEvent (published wire contract)
│       ├── module_boundaries.rs    # Bounded-context + debt::repayment import rules (ADR-0023)
│       ├── spec_traceability.rs    # Spec <-> test governance gate (ADR-0019)
│       ├── vo_value_objects.rs     # Blind spec tests for VO-01..VO-23
│       ├── fm_family_rbac.rs       # Blind spec tests for FM-01..FM-34
│       ├── ac_payment_accounts.rs  # Blind spec tests for AC-01..AC-22
│       ├── ld_ledger_immutability.rs # Blind spec tests for LD-01..LD-32
│       └── ln_loan_repayment.rs    # Blind spec tests for LN-01..LN-48 (excl. LN-22..27)
├── infrastructure/             # Database repositories & external service adapters
│   ├── build.rs                # Triggers rebuild when migrations/*.sql change
│   ├── Cargo.toml              # Features: `test-utils` gates `SpyPublisher` out of prod builds
│   ├── sam/                    # AWS SAM 3-stack templates (`template.yaml`, `data-stream-template.yaml`, `services-template.yaml`)
│   ├── src/
│   │   ├── db/
│   │   │   ├── migrations.rs   # Shared DSQL & PG16 migration engine + OCC retries
│   │   │   ├── pagination.rs   # Keyset cursor-based pagination utilities
│   │   │   ├── pool.rs         # Aurora DSQL connection pool (IAM auth + non-admin `create_service_pool`)
│   │   │   └── seed.rs         # Idempotent seeders (16 system categories, 11 system loan kinds)
│   │   ├── events/
│   │   │   ├── consumer.rs     # Shared SQS batch / EventBridge consumer harness
│   │   │   ├── eventbridge_publisher.rs # Direct EventBridge `PutEvents` adapter (ADR-0017)
│   │   │   ├── spy_publisher.rs         # In-memory test spy (`#[cfg(any(test, feature = "test-utils"))]`)
│   │   │   └── mod.rs
│   │   └── repositories/
│   │       ├── family_repository.rs          # DSQL `FamilyRepository` (`update` under `retry_on_occ`, `BEGIN READ ONLY`) & `MembershipReader`
│   │       ├── family_writes.rs              # Snapshot diff & targeted per-row SQL writes
│   │       ├── payment_account_repository.rs # DSQL `PaymentAccountRepository`
│   │       ├── snapshot_repository.rs        # DSQL `AccountSnapshotRepository` & ledger movement queries
│   │       ├── category_repository.rs        # DSQL `CategoryRepository`
│   │       ├── transaction_repository.rs     # DSQL `TransactionRepository` & ledger-side reversal
│   │       ├── loan_kind_repository.rs       # DSQL `LoanKindRepository`
│   │       ├── loan_repository.rs            # DSQL `LoanRepository` & `loan_payment_sql` queries/reversals
│   │       └── mod.rs
│   └── tests/
│       ├── family_repository_pg.rs          # Docker PG16 repository & concurrency tests (#[ignore])
│       ├── payment_account_repository_pg.rs # Docker PG16 account & snapshot tests (#[ignore])
│       ├── ledger_repository_pg.rs          # Docker PG16 category, transaction & amend tests (#[ignore])
│       ├── debt_repository_pg.rs            # Docker PG16 loan-kind, loan, payment & reversal tests (#[ignore])
│       ├── migration_invariants.rs          # Offline DSQL migration invariant checks
│       └── migrations_pg.rs                 # Docker PostgreSQL 16 migration test (#[ignore])
├── api/                        # Shared Axum middleware, auth extraction, RFC 9457 error mapping
│   ├── src/
│   │   ├── auth.rs             # UserIdentity, AuthClaims, {FAMILY,ACCOUNTS,LEDGER,DEBT}_ROUTE_POLICIES, stage-prefix stripper, X-Family-Id middleware
│   │   ├── errors.rs           # DomainError & AuthError -> RFC 9457 application/problem+json
│   │   └── response.rs         # Standard response helpers + security header layers (nosniff, no-store)
│   └── tests/
│       └── au_multi_family_auth.rs # Blind spec tests for AU-01..AU-08
├── .sqlx/                      # Offline SQLx query verification cache
└── lambdas/
    ├── accounts_service/       # Lambda: Payment Accounts REST API (6 endpoints)
    ├── cognito_pre_signup/     # Lambda: Cognito PreSignUp safe Google linking & takeover guard
    ├── debt_planner_service/   # Lambda: Debt Planner API (13 endpoints) + `debt_events` consumer & reconciliation sweep
    ├── exchange_rate_fetcher/  # Lambda: daily official rates (BNM CSV + ECB via Frankfurter), insert-only store
    ├── family_service/         # Lambda: Identity & Family REST API (9 endpoints)
    ├── ledger_service/         # Lambda: Ledger REST API (10 endpoints, incl. `GET /exchange-rates`) + `ledger_events` consumer
    ├── migrate_runner/         # Lambda: applies SQL migrations & system seeders at deploy time
    └── snapshot_worker/        # Lambda: watermarked AccountBalanceSnapshot consumer & nightly/month-end sweeps
```

## Tech Stack

- **Rust 1.100.0** with `edition = "2024"`
- **Axum 0.8** — async HTTP framework
- **SQLx 0.9** — compile-time verified SQL queries (with `.sqlx/` offline cache)
- **Aurora DSQL** via `aurora-dsql-sqlx-connector` (IAM auth + OCC retry)
- **AWS Lambda** via `lambda_runtime` + `lambda_http` + `cargo-lambda`
- **`rust_decimal`** — exact decimal arithmetic for money (never `f64`)
- **`nutype` + `email_address`** — validated domain value objects at construction and deserialization
- **`uuid`** v4 for PKs/tokens, v7 for time-sortable append logs and transactions

## Developer Commands

```bash
# Run lints across all crates and tests (zero warnings enforced)
cargo clippy --workspace --all-targets -- -D warnings

# Run all workspace unit, integration, spec traceability, and doc tests
cargo test --workspace

# Run declarative spec <-> test traceability gate alone
cargo test -p domain --test spec_traceability

# Run pure domain tests (fast, no DB required)
cargo test -p domain

# Run offline infrastructure unit + migration invariant tests (no Docker required)
cargo test -p infrastructure

# Run Docker-backed PostgreSQL 16 integration tests (requires Docker active)
cargo test -p infrastructure -- --ignored

# Build Lambda binaries for ARM64
cargo lambda build --release --arm64

# Prepare SQLx offline query cache (for CI without a live DB)
cargo sqlx prepare --workspace -- --all-targets

# Run dependency advisory audit (requires cargo-audit installed)
cargo audit
```

### Post-Pull Verification Checklist (Machine with Docker, AWS SAM CLI & `cargo-lambda`)

Run these steps after `git pull` on your full-toolchain machine before deploying:

1. **Step A — Rust Lints, Unit Tests, Coverage & Spec Traceability**:
   ```bash
   cd backend
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo llvm-cov -p domain --summary-only   # Verify >= 95% line coverage on domain/src/debt/repayment/
   ```
2. **Step B — Docker PostgreSQL 16 Schema & Layer 2a Suites** *(requires Docker active)*:
   ```bash
   cargo test -p infrastructure -- --ignored --test-threads=1
   cargo test -p ledger_service --test ledger_events_pg -- --ignored --test-threads=1
   cargo test -p debt_planner_service --test debt_events_pg -- --ignored --test-threads=1
   ```
3. **Step C — Dependency Vulnerability Audit**:
   ```bash
   cargo audit
   ```
4. **Step D — AWS SAM Template Validation & Linting (`cfn-lint`)**:
   ```bash
   cd infrastructure/sam
   sam validate -t template.yaml --lint
   sam validate -t data-stream-template.yaml --lint
   sam validate -t services-template.yaml --lint
   ```
5. **Step E — Cross-Compile ARM64 Lambda Binaries (`provided.al2023`, 9 binaries across 7 packages)**:
   ```bash
   cd ../..
   cargo lambda build --release --arm64 --package migrate_runner
   cargo lambda build --release --arm64 --package cognito_pre_signup
   cargo lambda build --release --arm64 --package family_service
   cargo lambda build --release --arm64 --package accounts_service
   cargo lambda build --release --arm64 --package ledger_service        # builds ledger_service + ledger_events
   cargo lambda build --release --arm64 --package debt_planner_service  # builds debt_planner_service + debt_events
   cargo lambda build --release --arm64 --package snapshot_worker
   cargo lambda build --release --arm64 --package exchange_rate_fetcher
   ```
6. **Step F — (Optional) Deploy & Verify Against Live AWS**: follow the [Deployment Hub](../documentation/deployment/README.md). A fresh cluster should report `"total_migrations": 44, "applied_now": 44, "active_async_jobs": 0` from `familyledger-migrate-{env}` (with `16` seeded system categories and `11` seeded system loan kinds).

## Deploying to AWS

Deployment runbooks live in the sibling `documentation/` repository (clone `backend/`, `documentation/` and `frontend-web/` side by side — see [ADR-0004](../documentation/decisions/0004-multi-repo-organization.md)).

- **Start here:** [`../documentation/deployment/README.md`](../documentation/deployment/README.md) — which runbook to follow, prerequisites, and the 8-step overview (Aurora DSQL → `core` → `data` → migrate → DB role → `services` → outputs → frontend).
- **Full runbook (bootstrap, day-2, teardown):** [`../documentation/deployment/aws-deployment-and-teardown.md`](../documentation/deployment/aws-deployment-and-teardown.md)
- **SAM templates & configs owned by this repo:** [`infrastructure/sam/README.md`](infrastructure/sam/README.md)

## Non-Negotiable Rules

See [`AGENTS.md`](AGENTS.md) and [`documentation/`](../documentation/) for the full list. Key constraints:

1. **Money = `rust_decimal::Decimal`** — never `f64`/`f32`
2. **All PKs = UUID v4/v7** — no SERIAL, no auto-increment
3. **Keyset pagination only** — no OFFSET
4. **`family_id` via verified `X-Family-Id` membership** — never trust unverified request bodies or query params (ADR-0011)
5. **Soft-deletes** (`deleted_at`) — never hard DELETE business data
6. **One DDL per migration file** — Aurora DSQL constraint
7. **`BEGIN READ ONLY`** for all read-only Lambda handlers
