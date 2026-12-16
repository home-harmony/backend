# FamilyLedger — AWS SAM Infrastructure Stacks

This directory contains Infrastructure-as-Code (IaC) templates for AWS SAM following the **Option B2 3-Stack 1-Way DAG** (`services` $\rightarrow$ `core` & `data`):

| Stack Name | Template File | Config File | Description | Idle Cost |
| :--- | :--- | :--- | :--- | :--- |
| `familyledger-core-dev` | `template.yaml` | `samconfig.toml` | Cognito User Pool (identity only; tenant context via `X-Family-Id`; optional MFA, `PreventUserExistenceErrors`, token revocation), optional Google IdP, `CognitoPreSignUpFunction` (safe account linking), Web Client, S3 SPA Bucket, CloudFront CDN with `FamilyLedgerSecurityHeadersPolicy` (HSTS, CSP, frame/nosniff) | **$0.00** |
| `familyledger-data-dev` | `data-stream-template.yaml` | `samconfig-data.toml` | Custom EventBridge Event Bus (`familyledger-events-dev`), least-privilege IAM Execution Roles (`FamilyLedgerServiceRole`, `FamilyLedgerWorkerRole`, `FamilyLedgerFxFetcherRole`, `FamilyLedgerMigrationRunnerRole`), and `FamilyLedgerMigrateRunnerFunction` (`familyledger-migrate-dev`) | **$0.00** |
| `familyledger-services-dev` | `services-template.yaml` | `samconfig-services.toml` | API Gateway HTTP API (`CognitoJwtAuthorizer`, `X-Family-Id` CORS, default route throttling: burst 100 / rate 50), 7 stateless Rust HTTP Lambdas (`family_service`, `accounts_service`, `ledger_service`, `debt_planner_service`, `recurring_service`, `budget_service`, `planning_service` — 61 routes total — with `DSQL_USER=familyledger_app`, importing exports from `core` and `data`), and 6 async/scheduled workers (`snapshot_worker`, `ledger_events`, `debt_events`, `recurring_events`, `planning_events`, `exchange_rate_fetcher` with SQS queues, DLQs, EventBridge rules, CloudWatch alarms, and Scheduler jobs) | **$0.00** |

> [!NOTE]
> **Event Publishing Architecture (ADR-0017)**: Amazon Kinesis Data Stream is disabled/removed due to fixed idle hourly fees ($10.80–$28.80/month). Rust service Lambdas publish domain events directly to the EventBridge bus (`events:PutEvents`) at **$0.00 idle cost**.

---

## 1. Core Stack (`familyledger-core-dev`) — Recreating Cleanly

Amazon Cognito does not support removing custom schema attributes (`family_id`, `family_role`) in-place via CloudFormation update. After removing the legacy `Schema` block (ADR-0011) and moving `FamilyLedgerApi` into `services-template.yaml`, update or recreate the core stack cleanly:

```powershell
# 1. Build the ARM64 Cognito PreSignUp Lambda binary (required by template.yaml)
cd ../..
cargo lambda build --release --arm64 --package cognito_pre_signup
cd infrastructure/sam

# 2. Delete existing core stack (only if recreating Cognito User Pool cleanly)
sam delete --stack-name familyledger-core-dev --region us-east-1 --no-prompts

# 3. Deploy clean stack (generates Cognito User Pool, Web Client, S3 SPA Bucket, CloudFront).
#    Pass GoogleClientId / GoogleClientSecret via --parameter-overrides if enabling Google Sign-In.
sam deploy --template-file template.yaml --config-file samconfig.toml --capabilities CAPABILITY_NAMED_IAM
```

After recreating `familyledger-core-dev`, update `COGNITO_USER_POOL_ID`, `COGNITO_CLIENT_ID`, `COGNITO_ISSUER`, and `CLOUDFRONT_URL` in `backend/.env.dev` from the stack outputs (`API_GATEWAY_URL` is exported by `familyledger-services-dev`).

---

## 2. Data, Event & Migration Stack (`familyledger-data-dev`)

### Build `migrate_runner`, Deploy & Invoke (Zero Idle Cost)
*(Ensure `cargo-lambda >= 1.9.2` and `zig >= 0.17.1` are installed via `scoop update cargo-lambda zig`.)*
```powershell
# 1. From backend/: build the ARM64 Lambda binary (outputs target/lambda/migrate_runner/bootstrap)
cargo lambda build --release --arm64 --package migrate_runner

# 2. From backend/infrastructure/sam/: validate and deploy
sam validate -t data-stream-template.yaml --lint
sam deploy --template-file data-stream-template.yaml --config-file samconfig-data.toml --capabilities CAPABILITY_NAMED_IAM --parameter-overrides "Environment=dev DsqlClusterIdentifier=<DSQL_ID>" --no-confirm-changeset

# 3. Invoke the migration runner against Aurora DSQL & verify report
aws lambda invoke --function-name familyledger-migrate-dev --region us-east-1 --log-type Tail --cli-binary-format raw-in-base64-out --payload '{}' target/migrate-response.json
Get-Content target/migrate-response.json
Remove-Item target/migrate-response.json -Force
```

> [!NOTE]
> **Runtime Database Role (`DSQL_USER`)**: Services running under `FamilyLedgerServiceRole` (`dsql:DbConnect` without `dsql:DbConnectAdmin`) must set `DSQL_USER` to an IAM-mapped non-admin DSQL role (see [`aws-deployment-and-teardown.md`](../../../documentation/deployment/aws-deployment-and-teardown.md)). On Sprint 3 upgrades (and fresh bootstraps), ensure `familyledger_app` has `GRANT UPDATE ON TABLE account_balance_snapshots TO familyledger_app;` (in addition to `SELECT, INSERT`) so monthly balance snapshot upserts succeed.

### Delete the Services & Data Stacks
*(Always delete `familyledger-services-dev` before `familyledger-data-dev` and `familyledger-core-dev` because `services` imports CloudFormation exports from both.)*
```powershell
sam delete --stack-name familyledger-services-dev --region us-east-1 --no-prompts
sam delete --stack-name familyledger-data-dev --region us-east-1 --no-prompts
```

---

## 3. Services Stack (`familyledger-services-dev`)

Deploy `familyledger-services-dev` **after** `familyledger-core-dev` (with legacy `FamilyLedgerApi` removed from `template.yaml`), `familyledger-data-dev`, `migrate_runner` invocation (`48` migrations / `30` async indexes + `16` seeded system categories + `11` seeded system loan kinds), and the `familyledger_app` / `familyledger_fx_writer` Aurora DSQL role bootstrap (including `GRANT UPDATE ON TABLE account_balance_snapshots` and `GRANT DELETE ON TABLE budget_envelopes` for draft replace-all). Clusters created before the Sprint 6 schema updates need a one-time schema recreate first ([§4.4C of the main runbook](../../../documentation/deployment/aws-deployment-and-teardown.md#44c-upgrading-a-sprint-5-environment-to-sprint-6)).

```powershell
# 1. From backend/: build the ARM64 service & worker Lambdas (11 packages -> 15 binaries total:
#    --package ledger_service also builds ledger_events;
#    --package debt_planner_service also builds debt_events;
#    --package recurring_service also builds recurring_events;
#    --package planning_service also builds planning_events)
cargo lambda build --release --arm64 --package family_service
cargo lambda build --release --arm64 --package accounts_service
cargo lambda build --release --arm64 --package ledger_service
cargo lambda build --release --arm64 --package debt_planner_service
cargo lambda build --release --arm64 --package recurring_service
cargo lambda build --release --arm64 --package budget_service
cargo lambda build --release --arm64 --package planning_service
cargo lambda build --release --arm64 --package snapshot_worker
cargo lambda build --release --arm64 --package exchange_rate_fetcher

# 2. From backend/infrastructure/sam/: validate and deploy (exports ApiGatewayUrl)
sam validate -t services-template.yaml --lint
sam deploy --template-file services-template.yaml --config-file samconfig-services.toml --parameter-overrides "Environment=dev DsqlClusterIdentifier=<DSQL_ID> CoreStackName=familyledger-core-dev DataStackName=familyledger-data-dev" --no-confirm-changeset
```

> [!NOTE]
> **Services stack parameters & routes**: `DsqlUser` (default `familyledger_app`; the `AllowedPattern` rejects `admin`) sets `DSQL_USER` on `family_service` (9 routes), `accounts_service` (6 routes), `ledger_service` (10 routes, including `PUT /transactions/{id}` so `ledger_service` emits RFC 9457 `405 METHOD_NOT_ALLOWED`, and `GET /exchange-rates`), `debt_planner_service` (16 routes, including `POST /loans/{id}/link`, `POST /loans/{id}/unlink`, `GET /loans/repayment-plan`, `POST /loans/repayment-plan/generate`, and `POST /loans/{id}/payments/{payment_id}/reverse`), `recurring_service` (8 routes), `budget_service` (4 routes), and `planning_service` (8 routes) — 61 HTTP routes total. Workers run under `FamilyLedgerWorkerRole` (`WorkerRoleArn`) as `DSQL_USER=familyledger_app`, and `exchange_rate_fetcher` runs under `FamilyLedgerFxFetcherRole` (`FxFetcherRoleArn`) as `DsqlFxUser` (`familyledger_fx_writer`). `budget_envelopes` requires `GRANT SELECT, INSERT, UPDATE, DELETE` for `familyledger_app` (draft replace-all). The `http://localhost:4200` CORS origin is added **only when `Environment=dev`** (`IsDev` condition); `staging`/`prod` allow only the CloudFront origin. Core `template.yaml` keeps its localhost Cognito callback by design.

> [!NOTE]
> **Exchange-rate fetcher (ADR-0016 amendment, FX-06)**: `familyledger-exchange-rate-fetcher-{env}` has no HTTP routes. The `ScheduleV2` `familyledger-exchange-rate-fetch-{env}` invokes it daily at `cron(30 16 * * ? *)` UTC (after the ECB publication). Each run fetches BNM (`https://www.bnm.md`, MDL rates) and Frankfurter (`https://api.frankfurter.app`, ECB rates against EUR) independently and stores them insert-only (a rerun on the same day stores nothing). If a provider fails, the other provider's rows are kept, the EMF metric `FamilyLedger/ExchangeRates` `FailedRateFetches` (dimensions `Environment`, `Provider`) is emitted and the invocation fails; after 2 Lambda async retries it lands in `familyledger-exchange-rate-fetch-dlq-{env}` (also the Scheduler's DLQ). Alarms: `…-exchange-rate-fetch-dlq-{env}`, `…-exchange-rate-failed-fetches-bnm-{env}`, `…-exchange-rate-failed-fetches-ecb-{env}`. `EXCHANGE_RATE_BNM_BASE_URL` / `EXCHANGE_RATE_FRANKFURTER_BASE_URL` are optional overrides (empty = default). The stack attaches `familyledger-exchange-rate-fetcher-dlq-{env}` (SQS send) to `familyledger-fx-fetcher-role-{env}`. Operations: [§4.9 of the main runbook](../../../documentation/deployment/aws-deployment-and-teardown.md#49-exchange-rate-fetcher-operations-exchange_rate_fetcher).

> [!NOTE]
> **Snapshot worker (ADR-0006)**: `familyledger-snapshot-worker-{env}` has no HTTP routes. It consumes `familyledger-snapshot-events-{env}` (Standard SQS: visibility 720 s, DLQ `…-dlq-{env}` after 5 receives; batch 10, 5 s window, `ReportBatchItemFailures`, max concurrency 2). That queue is fed by the `familyledger-snapshot-ledger-events-{env}` rule on the imported bus (`TransactionRecorded` / `TransactionReversed` / `TransactionDeleted` / `LoanPaymentReversalLedgerized` / `RecurringPaymentReversalLedgerized` / `GoalContributionReversalLedgerized`). Two `ScheduleV2` schedules also invoke it: `{"job":"nightly_sweep"}` at `cron(30 2 * * ? *)` and `{"job":"month_end_close"}` at `cron(10 0 1 * ? *)`, both UTC. It runs under `WorkerRoleArn` (`familyledger-worker-role-{env}`) with `familyledger-snapshot-worker-sqs-{env}` (SQS consume), so `CAPABILITY_IAM` is required and the deployer needs `iam:PassRole` to `scheduler.amazonaws.com`. Operations: [§4.7 of the main runbook](../../../documentation/deployment/aws-deployment-and-teardown.md#47-snapshot-worker-operations-snapshot_worker).

> [!NOTE]
> **Event-driven ledger choreography workers (`ledger_events`, `debt_events`, `recurring_events`, `planning_events`, ADR-0009)**: Built from `--package ledger_service` (`target/lambda/ledger_events/`), `--package debt_planner_service` (`target/lambda/debt_events/`), `--package recurring_service` (`target/lambda/recurring_events/`), and `--package planning_service` (`target/lambda/planning_events/`). `LedgerLoanPaymentEventsRule` routes `LoanPaymentRecorded` / `LoanPaymentReversed`, `RecurringPaymentRecorded` / `RecurringPaymentRecordReversed`, and `GoalContributionRecorded` / `GoalContributionReversed` to `LedgerEventsQueue`. `ledger_events` answers with `LoanPaymentLedgerized` / `LoanPaymentReversalLedgerized` (routed to `DebtEventsQueue`), `RecurringPaymentLedgerized` / `RecurringPaymentReversalLedgerized` (routed to `RecurringEventsQueue`), and `GoalContributionLedgerized` / `GoalContributionReversalLedgerized` (routed to `PlanningEventsQueue`); all four queues have 14-day DLQs + CloudWatch alarms. Each consumer bin also runs on a `rate(15 minutes)` Scheduler job (`{"job":"reconciliation_sweep"}`) that republishes pending events >= 10 min and emits EMF metrics under `FamilyLedger/Debt` (`StalePendingLoanPayments`, `FailedLoanPaymentLedgerizations`), `FamilyLedger/Recurring` (`StalePendingRecurringRecords`, `FailedRecurringRecordLedgerizations`), and `FamilyLedger/Planning` (`StalePendingGoalContributions`, `FailedGoalContributionLedgerizations`). Operations: [§4.8 of the main runbook](../../../documentation/deployment/aws-deployment-and-teardown.md#48-choreography-dlqs--reconciliation-sweep-operations-ledger_events-debt_events-recurring_events--planning_events).

> [!NOTE]
> **No real IDs in `samconfig-*.toml`**: `samconfig-data.toml` and `samconfig-services.toml` store `<YOUR_DSQL_CLUSTER_ID>` placeholders. Always pass the real `DsqlClusterIdentifier` via `--parameter-overrides` (or use `deploy.sh` / `deploy.ps1`) and never commit live AWS IDs.

---

## 4. AWS Deployment & Teardown Runbooks

> **Start at the [Deployment Hub](../../../documentation/deployment/README.md)** (in the sibling `documentation/` repository) — it explains which runbook to follow and in what order. The links below assume the three repositories are cloned side by side (`backend/`, `documentation/`, `frontend-web/`; see ADR-0004).

- **Live Smoke Tests**: [`documentation/deployment/smoke-tests.md`](../../../documentation/deployment/smoke-tests.md) — Cognito test users, API verification script (PowerShell and Bash) and browser checklist. Upgrading from Sprint 2/3 is covered in [§4.4 of the main runbook](../../../documentation/deployment/aws-deployment-and-teardown.md#44-upgrading-an-existing-sprint-23-environment-to-sprint-4).
- **Overall Product AWS Deployment, Operations & Teardown Guide**: [`documentation/deployment/aws-deployment-and-teardown.md`](../../../documentation/deployment/aws-deployment-and-teardown.md) — full Option B2 bootstrap across environments, day-2 operations, clean recreation, and complete teardown.
