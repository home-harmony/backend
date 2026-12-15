//! Layer 2a PostgreSQL 16 tests for the `planning_events` consumer and reconciliation sweep
//! (`SG-35`, `SG-36`).
//!
//! Run with Docker active:
//! `cargo test -p planning_service --test planning_events_pg -- --ignored`

use anyhow::{Context, Result};
use aws_lambda_events::event::sqs::{SqsEvent, SqsMessage};
use chrono::{DateTime, Duration, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, PaymentAccount, PaymentAccountRepository, RegisterAccountParams,
    },
    events::DomainEvent,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::LedgerEvent,
    planning::{
        ContributionIdempotencyPayload, ContributionLedgerStatus, ContributionListFilter,
        CreateGoalInput, GoalContribution, GoalName, PlanningEvent, RecordContributionInput,
        RecordContributionOutcome, SavingsGoal, SavingsGoalRepository,
    },
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, GoalContributionId, PositiveMoney, Role,
        SignedMoney, TransactionId, UserId,
    },
};
use infrastructure::{
    db::{migrations::run_postgres_migrations, seed::seed_system_loan_kinds},
    events::SpyPublisher,
    repositories::{DsqlFamilyRepository, DsqlPaymentAccountRepository, DsqlSavingsGoalRepository},
};
use planning_service::events::{handle_sqs_batch, run_reconciliation_sweep};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p planning_service --test planning_events_pg -- --ignored)"]
async fn sg_35_planning_events_links_transfer_and_reversal_rows_once_and_resets_bookkeeping()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlSavingsGoalRepository::new(pool.clone());
    let f = seed_fixture(&pool, "SG35 Family").await?;
    let goal = insert_goal(&repo, &f, "Summer trip").await?;
    let q = contribute(&repo, &f, &goal, Some(f.source_account_id)).await?;
    let now = Utc::now().trunc_subsecs(6);
    set_bookkeeping(&pool, q.id(), (3, Some(now - Duration::minutes(15)), None)).await?;

    // (a) GoalContributionLedgerized with T1, T1 again, then T2.
    let (t1, t2) = (
        transfer_row(&pool, &f).await?,
        transfer_row(&pool, &f).await?,
    );
    for (idx, transaction_id) in [t1, t1, t2].into_iter().enumerate() {
        let event = DomainEvent::Ledger(LedgerEvent::GoalContributionLedgerized {
            family_id: f.family_id,
            goal_id: goal.id(),
            contribution_id: q.id(),
            transaction_id,
            occurred_at: now,
        });
        assert_acknowledged(&repo, &format!("link-{idx}"), &event).await;
        let stored = stored_contribution(&repo, &f, &goal, q.id()).await?;
        assert_eq!(stored.linked_transaction_id(), Some(t1));
        assert_eq!(stored.ledger_status(), ContributionLedgerStatus::Ledgerized);
        assert_eq!(bookkeeping(&pool, q.id()).await?, (0, None, None));
    }

    // (b) Reverse Q, set bookkeeping, deliver GoalContributionReversalLedgerized X1 twice then X2.
    reverse(&repo, &f, &goal, &q).await?;
    set_bookkeeping(&pool, q.id(), (3, Some(now - Duration::minutes(15)), None)).await?;
    let (x1, x2) = (
        transfer_row(&pool, &f).await?,
        transfer_row(&pool, &f).await?,
    );
    for (idx, reversal_transaction_id) in [x1, x1, x2].into_iter().enumerate() {
        let event = DomainEvent::Ledger(LedgerEvent::GoalContributionReversalLedgerized {
            family_id: f.family_id,
            goal_id: goal.id(),
            contribution_id: q.id(),
            reversal_transaction_id,
            amendment_of_id: t1,
            source_account_id: Some(f.goal_account_id),
            destination_account_id: Some(f.source_account_id),
            amount: eur(10_000)?,
            original_occurred_at: now,
            reversed_by: f.owner.member_id(),
            occurred_at: now,
        });
        assert_acknowledged(&repo, &format!("reversal-{idx}"), &event).await;
        let stored = stored_contribution(&repo, &f, &goal, q.id()).await?;
        assert_eq!(stored.reversal_transaction_id(), Some(x1));
        assert_eq!(stored.linked_transaction_id(), Some(t1));
        assert_eq!(bookkeeping(&pool, q.id()).await?, (0, None, None));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p planning_service --test planning_events_pg -- --ignored)"]
async fn sg_36_sweep_republishes_expected_contributions_and_skips_bookkeeping_only() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlSavingsGoalRepository::new(pool.clone());
    let f = seed_fixture(&pool, "SG36 Family").await?;
    let goal = insert_goal(&repo, &f, "Summer trip").await?;

    let mut q_ids = Vec::new();
    for idx in 0..9 {
        let src = if idx >= 7 {
            None
        } else {
            Some(f.source_account_id)
        };
        q_ids.push(contribute(&repo, &f, &goal, src).await?.id());
    }
    let [q1, q2, q3, q4, q5, q6, q7, q8, q9] = q_ids[..] else {
        anyhow::bail!("expected nine contributions");
    };
    let now = Utc::now().trunc_subsecs(6);
    let ago = |minutes: i64| now - Duration::minutes(minutes);

    for (id, created) in [
        (q1, ago(11)),
        (q2, ago(5)),
        (q3, ago(11)),
        (q4, ago(11)),
        (q5, ago(11)),
        (q6, ago(60)),
        (q7, ago(11)),
        (q8, ago(60)),
        (q9, ago(60)),
    ] {
        set_created_at(&pool, id, created).await?;
    }
    link(&pool, q3, transfer_row(&pool, &f).await?).await?;
    set_reversed(&pool, q4, ago(11), &f).await?;
    link(&pool, q5, transfer_row(&pool, &f).await?).await?;
    set_reversed(&pool, q5, ago(11), &f).await?;
    set_bookkeeping(&pool, q6, (8, None, None)).await?;
    set_bookkeeping(&pool, q7, (0, None, Some(ago(30)))).await?;
    set_reversed(&pool, q9, ago(60), &f).await?;

    let spy = SpyPublisher::new();
    let report = run_reconciliation_sweep(&repo, &spy, now).await?;
    assert_eq!(report.republished_contribution_ids, vec![q1, q4]);
    assert_eq!(report.republished_reversal_contribution_ids, vec![q5]);
    assert_eq!(report.failed_contribution_ids, vec![q6]);
    assert_eq!(report.pending_count, 3);

    let published = spy.events().await;
    assert_eq!(published.len(), 3);
    assert!(matches!(
        &published[0],
        DomainEvent::Planning(PlanningEvent::GoalContributionRecorded { contribution_id, goal_name, .. })
            if *contribution_id == q1 && *goal_name == GoalName::try_new("Summer trip")?
    ));
    assert!(matches!(
        &published[1],
        DomainEvent::Planning(PlanningEvent::GoalContributionRecorded { contribution_id, .. })
            if *contribution_id == q4
    ));
    assert!(matches!(
        &published[2],
        DomainEvent::Planning(PlanningEvent::GoalContributionReversed { contribution_id, source_account_id: Some(_), destination_account_id: Some(_), .. })
            if *contribution_id == q5
    ));

    // Check ledger_status via list_contributions_keyset: Q8/Q9 are not_applicable.
    let entries = repo
        .list_contributions_keyset(
            f.family_id,
            goal.id(),
            ContributionListFilter {
                cursor: None,
                fetch_limit: 20,
            },
        )
        .await?;
    let status_of = |target: GoalContributionId| {
        entries
            .iter()
            .find(|c| c.id() == target)
            .map(GoalContribution::ledger_status)
    };
    assert_eq!(status_of(q1), Some(ContributionLedgerStatus::Pending));
    assert_eq!(status_of(q2), Some(ContributionLedgerStatus::Pending));
    assert_eq!(status_of(q3), Some(ContributionLedgerStatus::Ledgerized));
    assert_eq!(status_of(q4), Some(ContributionLedgerStatus::Pending));
    assert_eq!(status_of(q5), Some(ContributionLedgerStatus::Ledgerized));
    assert_eq!(status_of(q6), Some(ContributionLedgerStatus::Failed));
    assert_eq!(status_of(q7), Some(ContributionLedgerStatus::Failed));
    assert_eq!(status_of(q8), Some(ContributionLedgerStatus::NotApplicable));
    assert_eq!(status_of(q9), Some(ContributionLedgerStatus::NotApplicable));
    Ok(())
}

struct SeedFx {
    family_id: FamilyId,
    owner: FamilyActor,
    source_account_id: AccountId,
    goal_account_id: AccountId,
    now: DateTime<Utc>,
}

async fn start_migrated_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await?;
    run_postgres_migrations(&pool).await?;
    seed_system_loan_kinds(&pool).await?;
    Ok((container, pool))
}

async fn seed_fixture(pool: &PgPool, name: &str) -> Result<SeedFx> {
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let now = Utc::now().trunc_subsecs(6);
    let (family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        CurrencyCode::try_new("EUR")?,
        UserId::new_v4(),
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner = FamilyActor::new(family.members()[0].id(), Role::Owner, &[]);
    let family_id = family.id();
    fam_repo.insert_new(&family).await?;
    let src = seed_eur_account(&acct_repo, family_id, owner, "Checking", now).await?;
    let dst = seed_eur_account(&acct_repo, family_id, owner, "Savings", now).await?;
    Ok(SeedFx {
        family_id,
        owner,
        source_account_id: src.id(),
        goal_account_id: dst.id(),
        now,
    })
}

async fn seed_eur_account(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    owner: FamilyActor,
    name: &str,
    now: DateTime<Utc>,
) -> Result<PaymentAccount> {
    let cur = CurrencyCode::try_new("EUR")?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id,
            actor: owner,
            owner_member_id: owner.member_id(),
            name: AccountName::try_new(name)?,
            kind: AccountKind::BankAccount,
            currency: cur.clone(),
            opening_balance: SignedMoney::zero(cur),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
        },
        now,
    )?;
    repo.insert_new(&account).await?;
    Ok(account)
}

async fn insert_goal(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    name: &str,
) -> Result<SavingsGoal> {
    let dst = domain::ledger::AccountAccess {
        account_id: f.goal_account_id,
        owner_member_id: f.owner.member_id(),
        kind: AccountKind::BankAccount,
        currency: CurrencyCode::try_new("EUR")?,
        is_deleted: false,
    };
    let goal = SavingsGoal::create_at(
        f.family_id,
        f.owner,
        CreateGoalInput {
            name: name.to_owned(),
            target_amount: SignedMoney::new(
                Decimal::new(120_000, 2),
                CurrencyCode::try_new("EUR")?,
            ),
            target_date: None,
            linked_account_id: Some(f.goal_account_id),
            color: None,
            icon: None,
        },
        Some(&dst),
        f.now,
    )?;
    repo.insert_new(&goal).await?;
    Ok(goal)
}

async fn contribute(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    goal: &SavingsGoal,
    source_account_id: Option<AccountId>,
) -> Result<GoalContribution> {
    let key = Uuid::new_v4();
    let expected = ContributionIdempotencyPayload {
        goal_id: goal.id(),
        recorded_by: f.owner.member_id(),
        amount: eur(10_000)?,
        contributed_date: f.now.date_naive(),
        source_account_id,
        note: None,
    };
    let input = RecordContributionInput {
        amount: SignedMoney::new(Decimal::new(10_000, 2), CurrencyCode::try_new("EUR")?),
        contributed_date: f.now.date_naive(),
        source_account_id,
        note: None,
        idempotency_key: key,
    };
    let (out, _) = repo
        .record_contribution(
            f.family_id,
            goal.id(),
            key,
            &expected,
            move |g, saved, s, d| {
                g.record_contribution_at(f.owner, saved, s, d, input.clone(), f.now)
            },
        )
        .await?;
    match out {
        RecordContributionOutcome::Created(c) | RecordContributionOutcome::Replayed(c) => Ok(c),
    }
}

async fn reverse(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    goal: &SavingsGoal,
    c: &GoalContribution,
) -> Result<()> {
    repo.reverse_contribution(
        f.family_id,
        goal.id(),
        c.id(),
        move |g, saved, latest, entry, s| {
            g.reverse_contribution_at(
                f.owner,
                saved,
                latest,
                entry,
                s,
                f.now + Duration::minutes(1),
            )
        },
    )
    .await?;
    Ok(())
}

async fn stored_contribution(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    goal: &SavingsGoal,
    id: GoalContributionId,
) -> Result<GoalContribution> {
    repo.list_contributions_keyset(
        f.family_id,
        goal.id(),
        ContributionListFilter {
            cursor: None,
            fetch_limit: 50,
        },
    )
    .await?
    .into_iter()
    .find(|c| c.id() == id)
    .context("contribution must exist")
}

async fn assert_acknowledged(
    repo: &DsqlSavingsGoalRepository,
    message_id: &str,
    event: &DomainEvent,
) {
    let envelope = json!({
        "detail-type": event.detail_type(),
        "detail": event,
    })
    .to_string();
    let mut msg = SqsMessage::default();
    msg.message_id = Some(message_id.to_owned());
    msg.body = Some(envelope);
    let mut sqs = SqsEvent::default();
    sqs.records = vec![msg];
    let resp = handle_sqs_batch(repo, &sqs).await;
    assert!(
        resp.batch_item_failures.is_empty(),
        "message {message_id} must be acknowledged"
    );
}

async fn transfer_row(pool: &PgPool, f: &SeedFx) -> Result<TransactionId> {
    let tx_id = TransactionId::now_v7();
    sqlx::query(
        "INSERT INTO ledger_transactions \
         (id, family_id, recorded_by, kind, amount_value, amount_currency, \
          source_account_id, destination_account_id, occurred_at, created_at, idempotency_key) \
         VALUES ($1, $2, $3, 'transfer', 100.00, 'EUR', $4, $5, $6, $6, $7)",
    )
    .bind(tx_id.into_inner())
    .bind(f.family_id.into_inner())
    .bind(f.owner.member_id().into_inner())
    .bind(f.source_account_id.into_inner())
    .bind(f.goal_account_id.into_inner())
    .bind(f.now)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await?;
    Ok(tx_id)
}

async fn set_created_at(
    pool: &PgPool,
    id: GoalContributionId,
    created_at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("UPDATE goal_contributions SET created_at = $2 WHERE id = $1")
        .bind(id.into_inner())
        .bind(created_at)
        .execute(pool)
        .await?;
    Ok(())
}

async fn link(pool: &PgPool, id: GoalContributionId, tx_id: TransactionId) -> Result<()> {
    sqlx::query("UPDATE goal_contributions SET linked_transaction_id = $2 WHERE id = $1")
        .bind(id.into_inner())
        .bind(tx_id.into_inner())
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_reversed(
    pool: &PgPool,
    id: GoalContributionId,
    reversed_at: DateTime<Utc>,
    f: &SeedFx,
) -> Result<()> {
    sqlx::query("UPDATE goal_contributions SET reversed_at = $2, reversed_by = $3 WHERE id = $1")
        .bind(id.into_inner())
        .bind(reversed_at)
        .bind(f.owner.member_id().into_inner())
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_bookkeeping(
    pool: &PgPool,
    id: GoalContributionId,
    (attempts, last_repub, failed): (i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>),
) -> Result<()> {
    sqlx::query(
        "UPDATE goal_contributions SET ledger_attempts = $2, last_republished_at = $3, ledger_failed_at = $4 WHERE id = $1",
    )
    .bind(id.into_inner())
    .bind(attempts)
    .bind(last_repub)
    .bind(failed)
    .execute(pool)
    .await?;
    Ok(())
}

async fn bookkeeping(
    pool: &PgPool,
    id: GoalContributionId,
) -> Result<(i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
    let row = sqlx::query_as::<_, (i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
        "SELECT ledger_attempts, last_republished_at, ledger_failed_at FROM goal_contributions WHERE id = $1",
    )
    .bind(id.into_inner())
    .fetch_one(pool)
    .await?;
    Ok(row)
}

fn eur(cents: i64) -> Result<PositiveMoney> {
    Ok(PositiveMoney::new(
        Decimal::new(cents, 2),
        CurrencyCode::try_new("EUR")?,
    )?)
}
