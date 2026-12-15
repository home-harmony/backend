//! Layer 2a PostgreSQL 16 integration tests for [`DsqlSavingsGoalRepository`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure --test savings_goal_repository_pg -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, PaymentAccount, PaymentAccountRepository, RegisterAccountParams,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    planning::{
        ContributionIdempotencyPayload, ContributionListFilter, ContributionNote, CreateGoalInput,
        GoalContribution, GoalStatus, RecordContributionInput, RecordContributionOutcome,
        SavingsGoal, SavingsGoalRepository, UpdateGoalInput,
    },
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, GoalContributionId, GoalId, PositiveMoney,
        Role, SignedMoney, TransactionId, UserId,
    },
};
use infrastructure::{
    db::{migrations::run_postgres_migrations, seed::seed_system_loan_kinds},
    repositories::{DsqlFamilyRepository, DsqlPaymentAccountRepository, DsqlSavingsGoalRepository},
};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn sg_goal_crud_saved_sum_and_soft_delete_isolation() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlSavingsGoalRepository::new(pool.clone());
    let f1 = seed_fixture(&pool, "SG Repo F1").await?;
    let f2 = seed_fixture(&pool, "SG Repo F2").await?;

    let g1 = create_goal(&repo, &f1, "Summer trip", "1200.00", Some(f1.g_eur)).await?;
    let g2 = create_goal(&repo, &f1, "Reserve", "500.00", None).await?;
    let g_other = create_goal(&repo, &f2, "Other", "300.00", None).await?;

    // Contribute 100.00 + 50.00, reverse 50.00 -> current_saved on g1 is 100.00.
    let (c1, _) = record_contrib(
        &repo,
        &f1,
        g1.id(),
        "100.00",
        Some(f1.a_eur),
        None,
        Uuid::new_v4(),
    )
    .await?;
    let (c2, _) = record_contrib(
        &repo,
        &f1,
        g1.id(),
        "50.00",
        Some(f1.a_eur),
        Some("tmp"),
        Uuid::new_v4(),
    )
    .await?;
    reverse_contrib(&repo, &f1, g1.id(), c2.id()).await?;

    let (_, saved1) = repo
        .find_with_saved(f1.family_id, g1.id())
        .await?
        .context("g1 missing")?;
    assert_eq!(saved1.amount(), Decimal::new(10_000, 2));

    let list = repo.list_for_family(f1.family_id).await?;
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].0.id(), g1.id());
    assert_eq!(list[0].1.amount(), Decimal::new(10_000, 2));
    assert_eq!(list[1].0.id(), g2.id());

    // Update name and lower target -> Achieved.
    let target_80 = signed("80.00", "EUR")?;
    let next_target_date = d(2027, 6, 1)?;
    repo.update(f1.family_id, g1.id(), |goal, saved| {
        goal.update_at(
            f1.owner,
            UpdateGoalInput {
                name: "Updated Trip".to_owned(),
                target_amount: target_80.clone(),
                target_date: Some(next_target_date),
                linked_account_id: Some(f1.g_eur),
                color: Some("#112233".to_owned()),
                icon: Some("plane".to_owned()),
                status: None,
            },
            saved,
            None,
            f1.now,
        )?;
        Ok(((), Vec::new()))
    })
    .await?;
    let updated = repo
        .find_by_id(f1.family_id, g1.id())
        .await?
        .context("g1")?;
    assert_eq!(updated.status(), GoalStatus::Achieved);

    // Soft-delete g1: find_with_saved returns None, find_by_id keeps row, contributions kept.
    repo.update(f1.family_id, g1.id(), |goal, _| {
        goal.soft_delete_at(f1.owner, f1.now)?;
        Ok(((), Vec::new()))
    })
    .await?;
    assert!(repo.find_with_saved(f1.family_id, g1.id()).await?.is_none());
    let listed_after_del = repo.list_for_family(f1.family_id).await?;
    assert_eq!(listed_after_del.len(), 1);
    let kept_c = repo
        .list_contributions_keyset(
            f1.family_id,
            g1.id(),
            ContributionListFilter {
                cursor: None,
                fetch_limit: 10,
            },
        )
        .await?;
    assert_eq!(kept_c.len(), 2);
    assert_eq!(kept_c[1].id(), c1.id());

    // Cross-family isolation.
    assert!(repo.find_by_id(f1.family_id, g_other.id()).await?.is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn sg_contributions_idempotency_keyset_and_sweep_bookkeeping_exclusion() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlSavingsGoalRepository::new(pool.clone());
    let f = seed_fixture(&pool, "SG Sweep PG").await?;
    let g = create_goal(&repo, &f, "Emergency", "1000.00", Some(f.g_eur)).await?;

    let key = Uuid::new_v4();
    let expected = ContributionIdempotencyPayload {
        goal_id: g.id(),
        recorded_by: f.owner.member_id(),
        amount: pos("100.00", "EUR")?,
        contributed_date: f.now.date_naive(),
        source_account_id: Some(f.a_eur),
        note: Some(ContributionNote::try_new("bonus")?),
    };
    let (first, _) = record_contrib_with_key(&repo, &f, key, &expected).await?;
    let RecordContributionOutcome::Created(c_linked) = first else {
        anyhow::bail!("expected Created");
    };
    let (second, _) = record_contrib_with_key(&repo, &f, key, &expected).await?;
    assert!(matches!(second, RecordContributionOutcome::Replayed(r) if r.id() == c_linked.id()));

    // Conflict with different amount on same idempotency_key.
    let bad_expected = ContributionIdempotencyPayload {
        amount: pos("99.00", "EUR")?,
        ..expected.clone()
    };
    let conflict = record_contrib_with_key(&repo, &f, key, &bad_expected).await;
    assert!(matches!(
        conflict,
        Err(DomainError::IdempotencyConflict { .. })
    ));

    // Bookkeeping-only contribution (source = None).
    let (c_book, _) =
        record_contrib(&repo, &f, g.id(), "50.00", None, None, Uuid::new_v4()).await?;

    // Set both created_at 20 minutes ago and test claim_pending_ledgerization.
    let sweep_now = f.now + Duration::minutes(20);
    let cutoff = sweep_now - Duration::minutes(10);
    let claim = repo
        .claim_pending_ledgerization(sweep_now, cutoff, 100)
        .await?;
    assert_eq!(claim.recorded.len(), 1);
    assert_eq!(claim.recorded[0].contribution.id(), c_linked.id());
    assert!(claim.reversed.is_empty());
    assert!(claim.newly_failed.is_empty());

    // Bookkeeping-only entry is never claimed.
    let c_book_row = repo
        .list_contributions_keyset(
            f.family_id,
            g.id(),
            ContributionListFilter {
                cursor: Some(c_book.id()),
                fetch_limit: 5,
            },
        )
        .await?;
    assert_eq!(c_book_row.len(), 1);
    assert_eq!(c_book_row[0].id(), c_linked.id());

    // Link transaction and confirm first-store wins + bookkeeping reset.
    let tx1 = insert_dummy_tx(&pool, &f).await?;
    let tx2 = insert_dummy_tx(&pool, &f).await?;
    repo.link_contribution_transaction(f.family_id, c_linked.id(), tx1)
        .await?;
    repo.link_contribution_transaction(f.family_id, c_linked.id(), tx2)
        .await?;
    let all = repo
        .list_contributions_keyset(
            f.family_id,
            g.id(),
            ContributionListFilter {
                cursor: None,
                fetch_limit: 5,
            },
        )
        .await?;
    let linked = all
        .into_iter()
        .find(|c| c.id() == c_linked.id())
        .context("linked contribution")?;
    assert_eq!(linked.linked_transaction_id(), Some(tx1));
    assert_eq!(linked.ledger_attempts(), 0);
    Ok(())
}

struct SeedFx {
    family_id: FamilyId,
    owner: FamilyActor,
    a_eur: AccountId,
    g_eur: AccountId,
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
    let a_eur = seed_eur_account(&acct_repo, family_id, owner, "Checking", now).await?;
    let g_eur = seed_eur_account(&acct_repo, family_id, owner, "Savings", now).await?;
    Ok(SeedFx {
        family_id,
        owner,
        a_eur: a_eur.id(),
        g_eur: g_eur.id(),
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

async fn create_goal(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    name: &str,
    target: &str,
    linked: Option<AccountId>,
) -> Result<SavingsGoal> {
    let eur = CurrencyCode::try_new("EUR")?;
    let acct = linked.map(|id| domain::ledger::AccountAccess {
        account_id: id,
        owner_member_id: f.owner.member_id(),
        kind: AccountKind::BankAccount,
        currency: eur,
        is_deleted: false,
    });
    let goal = SavingsGoal::create_at(
        f.family_id,
        f.owner,
        CreateGoalInput {
            name: name.to_owned(),
            target_amount: signed(target, "EUR")?,
            target_date: Some(d(2027, 6, 1)?),
            linked_account_id: linked,
            color: None,
            icon: None,
        },
        acct.as_ref(),
        f.now,
    )?;
    repo.insert_new(&goal).await?;
    Ok(goal)
}

async fn record_contrib(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    goal_id: GoalId,
    amt: &str,
    src: Option<AccountId>,
    note: Option<&str>,
    key: Uuid,
) -> Result<(GoalContribution, Vec<domain::events::DomainEvent>)> {
    let expected = ContributionIdempotencyPayload {
        goal_id,
        recorded_by: f.owner.member_id(),
        amount: pos(amt, "EUR")?,
        contributed_date: f.now.date_naive(),
        source_account_id: src,
        note: ContributionNote::parse_optional(note.map(ToOwned::to_owned))?,
    };
    let (out, events) = record_contrib_with_key(repo, f, key, &expected).await?;
    match out {
        RecordContributionOutcome::Created(c) | RecordContributionOutcome::Replayed(c) => {
            Ok((c, events))
        }
    }
}

async fn record_contrib_with_key(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    key: Uuid,
    expected: &ContributionIdempotencyPayload,
) -> Result<(RecordContributionOutcome, Vec<domain::events::DomainEvent>), DomainError> {
    let input = RecordContributionInput {
        amount: SignedMoney::new(expected.amount.amount(), expected.amount.currency().clone()),
        contributed_date: expected.contributed_date,
        source_account_id: expected.source_account_id,
        note: expected.note.as_ref().map(|n| n.as_str().to_owned()),
        idempotency_key: key,
    };
    repo.record_contribution(
        f.family_id,
        expected.goal_id,
        key,
        expected,
        move |goal, saved, source, dst| {
            goal.record_contribution_at(f.owner, saved, source, dst, input.clone(), f.now)
        },
    )
    .await
}

async fn reverse_contrib(
    repo: &DsqlSavingsGoalRepository,
    f: &SeedFx,
    goal_id: GoalId,
    contribution_id: GoalContributionId,
) -> Result<()> {
    repo.reverse_contribution(
        f.family_id,
        goal_id,
        contribution_id,
        move |goal, saved, latest, c, source| {
            goal.reverse_contribution_at(
                f.owner,
                saved,
                latest,
                c,
                source,
                f.now + Duration::minutes(1),
            )
        },
    )
    .await?;
    Ok(())
}

async fn insert_dummy_tx(pool: &PgPool, f: &SeedFx) -> Result<TransactionId> {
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
    .bind(f.a_eur.into_inner())
    .bind(f.g_eur.into_inner())
    .bind(f.now)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await?;
    Ok(tx_id)
}

fn d(y: i32, m: u32, day: u32) -> Result<NaiveDate> {
    NaiveDate::from_ymd_opt(y, m, day).context("invalid date")
}

fn signed(amount: &str, code: &str) -> Result<SignedMoney> {
    Ok(SignedMoney::new(
        amount.parse::<Decimal>()?,
        CurrencyCode::try_new(code)?,
    ))
}

fn pos(amount: &str, code: &str) -> Result<PositiveMoney> {
    Ok(PositiveMoney::new(
        amount.parse::<Decimal>()?,
        CurrencyCode::try_new(code)?,
    )?)
}
