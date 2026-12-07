//! Layer 2a PostgreSQL 16 integration tests for [`DsqlPaymentAccountRepository`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, SubsecRound, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};

use domain::{
    accounts::{
        AccountKind, AccountName, BankName, LastFour, PaymentAccount, PaymentAccountRepository,
        RegisterAccountParams, UpdateAccountParams,
    },
    errors::DomainError,
    events::DomainEvent,
    family::{Family, FamilyName, FamilyRepository, InviteTtl, MemberDisplayName, TokenScope},
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, HexColor, MemberId, PositiveMoney, Role, SignedMoney,
        UserId,
    },
};
use infrastructure::{
    db::migrations::run_postgres_migrations,
    repositories::{DsqlFamilyRepository, DsqlPaymentAccountRepository},
};

struct FamilyFixture {
    family_id: FamilyId,
    owner_user_id: UserId,
    owner_member_id: MemberId,
    member_id: MemberId,
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn round_trip_insert_find_and_list_for_family_respects_include_deleted() -> Result<()> {
    let (_container, fam_repo, acct_repo) = start_repos().await?;
    let fixture = seed_family_with_member(&fam_repo, "Accounts Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let card = build_credit_card(&fixture, "Sapphire Card", t0)?;
    let cash = build_cash_account(&fixture, "Pocket Cash", t0 + Duration::seconds(1))?;
    let debit = build_debit_account(&fixture, "Old Checking", t0 + Duration::seconds(2))?;

    acct_repo.insert_new(&card).await?;
    acct_repo.insert_new(&cash).await?;
    acct_repo.insert_new(&debit).await?;
    soft_delete_account(&acct_repo, &fixture, debit.id(), t0 + Duration::seconds(5)).await?;

    assert!(
        acct_repo
            .find_by_id(fixture.family_id, AccountId::new_v4())
            .await?
            .is_none()
    );
    let loaded_card = acct_repo
        .find_by_id(fixture.family_id, card.id())
        .await?
        .context("credit card should round-trip via find_by_id")?;
    assert_eq!(loaded_card, card);
    assert!(
        acct_repo
            .find_by_id(fixture.family_id, debit.id())
            .await?
            .context("soft-deleted account must still load via find_by_id")?
            .is_deleted()
    );
    assert_listed_ids(
        &acct_repo,
        fixture.family_id,
        false,
        &[card.id(), cash.id()],
    )
    .await?;
    assert_listed_ids(
        &acct_repo,
        fixture.family_id,
        true,
        &[card.id(), cash.id(), debit.id()],
    )
    .await
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn atomic_update_persists_details_and_soft_delete_while_preserving_immutable_fields()
-> Result<()> {
    let (_container, fam_repo, acct_repo) = start_repos().await?;
    let fixture = seed_family_with_member(&fam_repo, "Update Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let card = build_credit_card(&fixture, "Initial Card", t0)?;
    acct_repo.insert_new(&card).await?;

    let updated = apply_card_details_update(&acct_repo, &fixture, card.id()).await?;
    assert!(updated.events.is_empty());
    let reloaded = acct_repo
        .find_by_id(fixture.family_id, card.id())
        .await?
        .context("updated account should exist")?;
    assert_updated_card_fields(&reloaded, &card);

    let deleted_at = t0 + Duration::seconds(10);
    soft_delete_account(&acct_repo, &fixture, card.id(), deleted_at).await?;
    let after_delete = acct_repo
        .find_by_id(fixture.family_id, card.id())
        .await?
        .context("soft-deleted account should remain persisted")?;
    assert_eq!(after_delete.deleted_at(), Some(deleted_at));

    let deleted_err = apply_card_details_update(&acct_repo, &fixture, card.id())
        .await
        .expect_err("updating soft-deleted account must fail");
    assert!(matches!(deleted_err, DomainError::AccountDeleted { .. }));

    let missing_id = AccountId::new_v4();
    let missing_err = apply_card_details_update(&acct_repo, &fixture, missing_id)
        .await
        .expect_err("updating unknown account must fail");
    assert_eq!(
        missing_err,
        DomainError::AccountNotFound {
            account_id: missing_id
        }
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn cross_tenant_isolation_blocks_reads_and_updates_from_other_family() -> Result<()> {
    let (_container, fam_repo, acct_repo) = start_repos().await?;
    let fam_a = seed_family_with_member(&fam_repo, "Tenant A").await?;
    let fam_b = seed_family_with_member(&fam_repo, "Tenant B").await?;
    let account_a = build_credit_card(&fam_a, "Tenant A Card", Utc::now().trunc_subsecs(6))?;
    acct_repo.insert_new(&account_a).await?;

    assert!(
        acct_repo
            .find_by_id(fam_b.family_id, account_a.id())
            .await?
            .is_none()
    );
    assert!(
        acct_repo
            .list_for_family(fam_b.family_id, true)
            .await?
            .is_empty()
    );

    let err = acct_repo
        .update(fam_b.family_id, account_a.id(), |acct| {
            let events = acct.soft_delete(fam_b.owner_member_id, Role::Owner, &[])?;
            Ok(((), events))
        })
        .await
        .expect_err("cross-tenant update must fail");
    assert_eq!(
        err,
        DomainError::AccountNotFound {
            account_id: account_a.id()
        }
    );

    let intact = acct_repo
        .find_by_id(fam_a.family_id, account_a.id())
        .await?
        .context("Tenant A account must remain intact")?;
    assert!(!intact.is_deleted());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn insert_new_rejects_soft_deleted_and_unknown_owner_member_with_member_not_found()
-> Result<()> {
    let (_container, fam_repo, acct_repo) = start_repos().await?;
    let fixture = seed_family_with_member(&fam_repo, "Member Guard Home").await?;
    remove_fixture_member(&fam_repo, &fixture).await?;

    let t0 = Utc::now().trunc_subsecs(6);
    let for_removed = build_account_for_owner(&fixture, fixture.member_id, "Removed", t0)?;
    let removed_err = acct_repo
        .insert_new(&for_removed)
        .await
        .expect_err("soft-deleted owner must be rejected");
    assert_eq!(
        removed_err,
        DomainError::MemberNotFound {
            member_id: fixture.member_id
        }
    );

    let unknown_id = MemberId::new_v4();
    let for_unknown = build_account_for_owner(&fixture, unknown_id, "Unknown", t0)?;
    let unknown_err = acct_repo
        .insert_new(&for_unknown)
        .await
        .expect_err("unknown owner must be rejected");
    assert_eq!(
        unknown_err,
        DomainError::MemberNotFound {
            member_id: unknown_id
        }
    );
    assert!(
        acct_repo
            .list_for_family(fixture.family_id, true)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_soft_deletes_serialize_with_exactly_one_winner() -> Result<()> {
    let (_container, fam_repo, acct_repo) = start_repos().await?;
    let fixture = seed_family_with_member(&fam_repo, "Concurrent Delete Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let card = build_credit_card(&fixture, "Shared Card", t0)?;
    acct_repo.insert_new(&card).await?;

    let (r1, r2) = tokio::join!(
        soft_delete_account_raw(&acct_repo, &fixture, card.id(), t0 + Duration::seconds(1)),
        soft_delete_account_raw(&acct_repo, &fixture, card.id(), t0 + Duration::seconds(2)),
    );
    assert_one_ok_and_one_deleted(r1, r2, card.id())?;

    let reloaded = acct_repo
        .find_by_id(fixture.family_id, card.id())
        .await?
        .context("card should remain persisted as soft-deleted")?;
    assert!(reloaded.is_deleted());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_detail_update_and_soft_delete_never_resurrect_deleted_account() -> Result<()> {
    let (_container, fam_repo, acct_repo) = start_repos().await?;
    let fixture = seed_family_with_member(&fam_repo, "Concurrent Mutate Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let card = build_credit_card(&fixture, "Original Name", t0)?;
    acct_repo.insert_new(&card).await?;

    let (r_update, r_delete) = tokio::join!(
        apply_card_details_update(&acct_repo, &fixture, card.id()),
        soft_delete_account_raw(&acct_repo, &fixture, card.id(), t0 + Duration::seconds(3)),
    );
    r_delete?;

    let reloaded = acct_repo
        .find_by_id(fixture.family_id, card.id())
        .await?
        .context("card must exist after concurrent update/delete")?;
    assert!(reloaded.is_deleted());
    match r_update {
        Ok(_) => assert_eq!(reloaded.name().as_str(), "Renamed Reserve"),
        Err(DomainError::AccountDeleted { account_id }) => {
            assert_eq!(account_id, card.id());
            assert_eq!(reloaded.name().as_str(), "Original Name");
        }
        Err(other) => anyhow::bail!("unexpected concurrent update error: {other:?}"),
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn update_rolls_back_and_persists_nothing_when_closure_returns_err() -> Result<()> {
    let (_container, fam_repo, acct_repo) = start_repos().await?;
    let fixture = seed_family_with_member(&fam_repo, "Rollback Home").await?;
    let card = build_credit_card(&fixture, "Stable Card", Utc::now().trunc_subsecs(6))?;
    acct_repo.insert_new(&card).await?;

    let params = build_updated_card_params(fixture.owner_member_id)?;
    let res = acct_repo
        .update(fixture.family_id, card.id(), move |acct| {
            acct.update_details(params.clone())?;
            Err::<((), Vec<DomainEvent>), DomainError>(DomainError::InvariantViolation {
                message: "force rollback".to_owned(),
            })
        })
        .await;
    assert!(matches!(res, Err(DomainError::InvariantViolation { .. })));

    let reloaded = acct_repo
        .find_by_id(fixture.family_id, card.id())
        .await?
        .context("card must remain intact after rollback")?;
    assert_eq!(reloaded, card);
    Ok(())
}

async fn start_repos() -> Result<(
    ContainerAsync<Postgres>,
    DsqlFamilyRepository,
    DsqlPaymentAccountRepository,
)> {
    let (container, pool) = start_migrated_postgres().await?;
    Ok((
        container,
        DsqlFamilyRepository::new(pool.clone()),
        DsqlPaymentAccountRepository::new(pool),
    ))
}

async fn remove_fixture_member(
    fam_repo: &DsqlFamilyRepository,
    fixture: &FamilyFixture,
) -> Result<()> {
    let owner_uid = fixture.owner_user_id;
    let removed_id = fixture.member_id;
    fam_repo
        .update(fixture.family_id, TokenScope::None, move |fam| {
            let events = fam.remove_member(owner_uid, removed_id)?;
            Ok(((), events))
        })
        .await?;
    Ok(())
}

async fn assert_listed_ids(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    include_deleted: bool,
    expected: &[AccountId],
) -> Result<()> {
    let listed = repo.list_for_family(family_id, include_deleted).await?;
    let actual: Vec<AccountId> = listed.iter().map(PaymentAccount::id).collect();
    assert_eq!(actual, expected);
    Ok(())
}

async fn start_migrated_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await?;
    run_postgres_migrations(&pool).await?;
    Ok((container, pool))
}

async fn seed_family_with_member(
    repo: &DsqlFamilyRepository,
    family_name: &str,
) -> Result<FamilyFixture> {
    let now = Utc::now().trunc_subsecs(6);
    let owner_user_id = UserId::new_v4();
    let member_user_id = UserId::new_v4();
    let (mut family, _) = Family::create_at(
        FamilyName::try_new(family_name)?,
        CurrencyCode::try_new("USD")?,
        owner_user_id,
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner_member_id = family.members()[0].id();
    let (invite, _) = family.create_invite_at(
        owner_user_id,
        Role::Member,
        vec![],
        None,
        InviteTtl::from_hours(24)?,
        now,
    )?;
    let (member, _) = family.accept_invite_at(
        invite.token().context("raw invite token")?,
        member_user_id,
        MemberDisplayName::try_new("Partner")?,
        now,
    )?;
    repo.insert_new(&family).await?;

    Ok(FamilyFixture {
        family_id: family.id(),
        owner_user_id,
        owner_member_id,
        member_id: member.id(),
    })
}

fn build_credit_card(
    fixture: &FamilyFixture,
    name: &str,
    now: DateTime<Utc>,
) -> Result<PaymentAccount> {
    let usd = CurrencyCode::try_new("USD")?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id: fixture.family_id,
            caller_member_id: fixture.owner_member_id,
            caller_role: Role::Owner,
            caller_permissions: vec![],
            owner_member_id: fixture.owner_member_id,
            name: AccountName::try_new(name)?,
            kind: AccountKind::CreditCard,
            currency: usd.clone(),
            opening_balance: SignedMoney::new(Decimal::new(-12505678, 4), usd.clone()),
            credit_limit: Some(PositiveMoney::new(Decimal::new(500000, 2), usd)?),
            last_four: Some(LastFour::try_new("4242")?),
            bank_name: Some(BankName::try_new("Chase")?),
            color: Some(HexColor::try_new("#1a2b3c")?),
            included_in_budget: true,
        },
        now,
    )?;
    Ok(account)
}

fn build_cash_account(
    fixture: &FamilyFixture,
    name: &str,
    now: DateTime<Utc>,
) -> Result<PaymentAccount> {
    let eur = CurrencyCode::try_new("EUR")?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id: fixture.family_id,
            caller_member_id: fixture.member_id,
            caller_role: Role::Member,
            caller_permissions: vec![],
            owner_member_id: fixture.member_id,
            name: AccountName::try_new(name)?,
            kind: AccountKind::Cash,
            currency: eur.clone(),
            opening_balance: SignedMoney::new(Decimal::new(25000, 2), eur),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: false,
        },
        now,
    )?;
    Ok(account)
}

fn build_debit_account(
    fixture: &FamilyFixture,
    name: &str,
    now: DateTime<Utc>,
) -> Result<PaymentAccount> {
    let gbp = CurrencyCode::try_new("GBP")?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id: fixture.family_id,
            caller_member_id: fixture.owner_member_id,
            caller_role: Role::Owner,
            caller_permissions: vec![],
            owner_member_id: fixture.owner_member_id,
            name: AccountName::try_new(name)?,
            kind: AccountKind::DebitCard,
            currency: gbp.clone(),
            opening_balance: SignedMoney::zero(gbp),
            credit_limit: None,
            last_four: Some(LastFour::try_new("9012")?),
            bank_name: Some(BankName::try_new("Monzo")?),
            color: None,
            included_in_budget: true,
        },
        now,
    )?;
    Ok(account)
}

fn build_account_for_owner(
    fixture: &FamilyFixture,
    owner_member_id: MemberId,
    name: &str,
    now: DateTime<Utc>,
) -> Result<PaymentAccount> {
    let usd = CurrencyCode::try_new("USD")?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id: fixture.family_id,
            caller_member_id: fixture.owner_member_id,
            caller_role: Role::Owner,
            caller_permissions: vec![],
            owner_member_id,
            name: AccountName::try_new(name)?,
            kind: AccountKind::BankAccount,
            currency: usd.clone(),
            opening_balance: SignedMoney::zero(usd),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
        },
        now,
    )?;
    Ok(account)
}

fn build_updated_card_params(caller_member_id: MemberId) -> Result<UpdateAccountParams> {
    let usd = CurrencyCode::try_new("USD")?;
    Ok(UpdateAccountParams {
        caller_member_id,
        caller_role: Role::Owner,
        caller_permissions: vec![],
        name: AccountName::try_new("Renamed Reserve")?,
        credit_limit: Some(PositiveMoney::new(Decimal::new(850000, 2), usd)?),
        last_four: Some(LastFour::try_new("9999")?),
        bank_name: Some(BankName::try_new("Amex")?),
        color: Some(HexColor::try_new("#FFAA00")?),
        included_in_budget: false,
    })
}

async fn apply_card_details_update(
    repo: &DsqlPaymentAccountRepository,
    fixture: &FamilyFixture,
    account_id: AccountId,
) -> Result<domain::shared_kernel::Updated<()>, DomainError> {
    let params = build_updated_card_params(fixture.owner_member_id).map_err(|err| {
        DomainError::Internal {
            message: err.to_string(),
        }
    })?;
    repo.update(fixture.family_id, account_id, move |acct| {
        let events = acct.update_details(params.clone())?;
        Ok(((), events))
    })
    .await
}

async fn soft_delete_account(
    repo: &DsqlPaymentAccountRepository,
    fixture: &FamilyFixture,
    account_id: AccountId,
    now: DateTime<Utc>,
) -> Result<()> {
    soft_delete_account_raw(repo, fixture, account_id, now).await?;
    Ok(())
}

async fn soft_delete_account_raw(
    repo: &DsqlPaymentAccountRepository,
    fixture: &FamilyFixture,
    account_id: AccountId,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let caller = fixture.owner_member_id;
    repo.update(fixture.family_id, account_id, move |acct| {
        let events = acct.soft_delete_at(caller, Role::Owner, &[], now)?;
        Ok(((), events))
    })
    .await
    .map(|_| ())
}

fn assert_updated_card_fields(reloaded: &PaymentAccount, original: &PaymentAccount) {
    assert_eq!(reloaded.id(), original.id());
    assert_eq!(reloaded.family_id(), original.family_id());
    assert_eq!(reloaded.owner_member_id(), original.owner_member_id());
    assert_eq!(reloaded.kind(), original.kind());
    assert_eq!(reloaded.currency(), original.currency());
    assert_eq!(reloaded.opening_balance(), original.opening_balance());
    assert_eq!(reloaded.created_at(), original.created_at());
    assert_eq!(reloaded.name().as_str(), "Renamed Reserve");
    assert_eq!(
        reloaded.credit_limit().map(PositiveMoney::amount),
        Some(Decimal::new(850000, 2))
    );
    assert_eq!(reloaded.last_four().map(LastFour::as_str), Some("9999"));
    assert_eq!(reloaded.bank_name().map(BankName::as_str), Some("Amex"));
    assert_eq!(reloaded.color().map(HexColor::as_str), Some("#FFAA00"));
    assert!(!reloaded.included_in_budget());
    assert!(!reloaded.is_deleted());
}

fn assert_one_ok_and_one_deleted(
    r1: Result<(), DomainError>,
    r2: Result<(), DomainError>,
    expected_id: AccountId,
) -> Result<()> {
    match (r1, r2) {
        (Ok(()), Err(DomainError::AccountDeleted { account_id }))
        | (Err(DomainError::AccountDeleted { account_id }), Ok(()))
            if account_id == expected_id =>
        {
            Ok(())
        }
        (a, b) => anyhow::bail!("expected 1 Ok and 1 AccountDeleted, got ({a:?}, {b:?})"),
    }
}
