//! Shared Layer 2b HTTP test harness and in-memory fakes for `accounts_service`.
#![allow(dead_code)]

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use lambda_http::{
    aws_lambda_events::apigw::{
        ApiGatewayRequestAuthorizer, ApiGatewayRequestAuthorizerJwtDescription,
        ApiGatewayV2httpRequestContext,
    },
    request::RequestContext,
};
use serde_json::Value;
use tokio::sync::Mutex;
use tower::ServiceExt;

use accounts_service::{AppState, build_router};
use chrono::{DateTime, Utc};
use domain::{
    entities::{
        AccountBalanceSnapshot, AccountBalanceSnapshotParams, PaymentAccount,
        RegisterAccountParams, WATERMARK_LAG,
    },
    errors::DomainError,
    events::DomainEvent,
    ports::{
        AccountBalanceReader, AccountSnapshotRepository, BalanceInputs, LedgerMovement,
        MemberAccess, MembershipReader, PaymentAccountRepository, RebuildScope, Updated,
    },
    value_objects::{
        AccountId, AccountKind, AccountName, BankName, CurrencyCode, FamilyId, HexColor, LastFour,
        MemberId, Money, Permission, PositiveMoney, Role, SignedMoney, SnapshotId, UserId,
        YearMonth,
    },
};
use infrastructure::events::SpyPublisher;

/// Captured HTTP response metadata and body bytes for Layer 2b assertions.
pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

/// An authenticated test actor with its user/member IDs and RBAC role/permissions.
#[derive(Debug, Clone)]
pub struct TestActor {
    pub user_id: UserId,
    pub member_id: MemberId,
    pub role: Role,
    pub permissions: Vec<Permission>,
}

/// Complete 4-role + Guest permission matrix fixture for one family workspace.
#[derive(Debug, Clone)]
pub struct RoleMatrixFixture {
    pub family_id: FamilyId,
    pub other_family_id: FamilyId,
    pub owner: TestActor,
    pub member: TestActor,
    pub child: TestActor,
    pub guest_none: TestActor,
    pub guest_view: TestActor,
    pub guest_manage: TestActor,
    pub guest_both: TestActor,
    pub removed_member: TestActor,
    pub outsider_user_id: UserId,
}

/// In-memory [`PaymentAccountRepository`] fake for Layer 2b Axum handler tests.
#[derive(Default)]
pub struct InMemoryAccountRepo {
    accounts: Mutex<Vec<PaymentAccount>>,
    fail_all: Option<String>,
    fail_on_write: Option<String>,
}

/// In-memory [`MembershipReader`] fake for Layer 2b Axum handler tests.
#[derive(Default)]
pub struct InMemoryMembershipReader {
    members: Mutex<Vec<(FamilyId, TestActor)>>,
    fail_all: Option<String>,
}

/// In-memory [`AccountSnapshotRepository`] fake for Layer 2b Axum and snapshot service tests.
#[derive(Default)]
pub struct InMemorySnapshotRepo {
    accounts: Mutex<Vec<PaymentAccount>>,
    snapshots: Arc<Mutex<Vec<AccountBalanceSnapshot>>>,
    movements: Mutex<Vec<(FamilyId, LedgerMovement)>>,
    fail_all: Option<String>,
}

/// In-memory [`AccountBalanceReader`] fake for Layer 2b Axum handler tests.
#[derive(Default)]
pub struct InMemoryBalanceReader {
    snapshots: Arc<Mutex<Vec<AccountBalanceSnapshot>>>,
    movements: Mutex<Vec<(FamilyId, LedgerMovement)>>,
    fail_all: Option<String>,
}

impl InMemoryAccountRepo {
    pub fn with_accounts(accounts: Vec<PaymentAccount>) -> Self {
        Self {
            accounts: Mutex::new(accounts),
            fail_all: None,
            fail_on_write: None,
        }
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            accounts: Mutex::new(Vec::new()),
            fail_all: Some(message.into()),
            fail_on_write: None,
        }
    }

    pub fn failing_on_write(accounts: Vec<PaymentAccount>, message: impl Into<String>) -> Self {
        Self {
            accounts: Mutex::new(accounts),
            fail_all: None,
            fail_on_write: Some(message.into()),
        }
    }

    pub async fn stored_account(&self, account_id: AccountId) -> Option<PaymentAccount> {
        self.accounts
            .lock()
            .await
            .iter()
            .find(|a| a.id() == account_id)
            .cloned()
    }

    fn check_fail_all(&self) -> Result<(), DomainError> {
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        Ok(())
    }

    fn check_fail_write(&self) -> Result<(), DomainError> {
        if let Some(message) = &self.fail_on_write {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        Ok(())
    }
}

impl PaymentAccountRepository for InMemoryAccountRepo {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<Option<PaymentAccount>, DomainError> {
        self.check_fail_all()?;
        Ok(self
            .accounts
            .lock()
            .await
            .iter()
            .find(|a| a.family_id() == family_id && a.id() == account_id)
            .cloned())
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> Result<Vec<PaymentAccount>, DomainError> {
        self.check_fail_all()?;
        Ok(self
            .accounts
            .lock()
            .await
            .iter()
            .filter(|a| a.family_id() == family_id && (include_deleted || !a.is_deleted()))
            .cloned()
            .collect())
    }

    async fn insert_new(&self, account: &PaymentAccount) -> Result<(), DomainError> {
        self.check_fail_all()?;
        self.check_fail_write()?;
        let mut guard = self.accounts.lock().await;
        if guard.iter().any(|a| a.id() == account.id()) {
            return Err(DomainError::Internal {
                message: "Duplicate account ID in InMemoryAccountRepo".to_owned(),
            });
        }
        guard.push(account.clone());
        Ok(())
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut PaymentAccount) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        self.check_fail_all()?;
        let mut guard = self.accounts.lock().await;
        let idx = guard
            .iter()
            .position(|a| a.family_id() == family_id && a.id() == account_id)
            .ok_or(DomainError::AccountNotFound { account_id })?;
        let mut working = guard[idx].clone();
        let (value, events) = op(&mut working)?;
        self.check_fail_write()?;
        guard[idx] = working;
        Ok(Updated { value, events })
    }
}

impl InMemoryMembershipReader {
    pub fn from_fixture(fixture: &RoleMatrixFixture) -> Self {
        let fid = fixture.family_id;
        let members = vec![
            (fid, fixture.owner.clone()),
            (fid, fixture.member.clone()),
            (fid, fixture.child.clone()),
            (fid, fixture.guest_none.clone()),
            (fid, fixture.guest_view.clone()),
            (fid, fixture.guest_manage.clone()),
            (fid, fixture.guest_both.clone()),
            (fixture.other_family_id, fixture.owner.clone()),
        ];
        Self {
            members: Mutex::new(members),
            fail_all: None,
        }
    }
}

impl MembershipReader for InMemoryMembershipReader {
    async fn find_active_membership(
        &self,
        family_id: FamilyId,
        user_id: UserId,
    ) -> Result<Option<MemberAccess>, DomainError> {
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        Ok(self
            .members
            .lock()
            .await
            .iter()
            .find(|(fid, actor)| *fid == family_id && actor.user_id == user_id)
            .map(|(_, actor)| MemberAccess {
                member_id: actor.member_id,
                role: actor.role,
                permissions: actor.permissions.clone(),
            }))
    }

    async fn is_active_member(
        &self,
        family_id: FamilyId,
        member_id: MemberId,
    ) -> Result<bool, DomainError> {
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        Ok(self
            .members
            .lock()
            .await
            .iter()
            .any(|(fid, actor)| *fid == family_id && actor.member_id == member_id))
    }
}

impl RoleMatrixFixture {
    pub fn new() -> Self {
        Self {
            family_id: FamilyId::new_v4(),
            other_family_id: FamilyId::new_v4(),
            owner: actor(Role::Owner, vec![]),
            member: actor(Role::Member, vec![]),
            child: actor(Role::Child, vec![]),
            guest_none: actor(Role::Guest, vec![]),
            guest_view: actor(Role::Guest, vec![Permission::ViewAllAccounts]),
            guest_manage: actor(Role::Guest, vec![Permission::ManageOwnAccounts]),
            guest_both: actor(
                Role::Guest,
                vec![Permission::ViewAllAccounts, Permission::ManageOwnAccounts],
            ),
            removed_member: actor(Role::Member, vec![]),
            outsider_user_id: UserId::new_v4(),
        }
    }

    pub fn family_header(&self) -> String {
        self.family_id.to_string()
    }
}

impl InMemorySnapshotRepo {
    pub fn with_snapshots(snapshots: Vec<AccountBalanceSnapshot>) -> Self {
        Self {
            accounts: Mutex::new(Vec::new()),
            snapshots: Arc::new(Mutex::new(snapshots)),
            movements: Mutex::new(Vec::new()),
            fail_all: None,
        }
    }

    pub fn with_state(
        accounts: Vec<PaymentAccount>,
        snapshots: Vec<AccountBalanceSnapshot>,
        movements: Vec<(FamilyId, LedgerMovement)>,
    ) -> Self {
        Self {
            accounts: Mutex::new(accounts),
            snapshots: Arc::new(Mutex::new(snapshots)),
            movements: Mutex::new(movements),
            fail_all: None,
        }
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            accounts: Mutex::new(Vec::new()),
            snapshots: Arc::new(Mutex::new(Vec::new())),
            movements: Mutex::new(Vec::new()),
            fail_all: Some(message.into()),
        }
    }

    pub fn snapshots_handle(&self) -> Arc<Mutex<Vec<AccountBalanceSnapshot>>> {
        Arc::clone(&self.snapshots)
    }

    pub async fn all_snapshots(&self) -> Vec<AccountBalanceSnapshot> {
        self.snapshots.lock().await.clone()
    }

    pub async fn push_movement(&self, family_id: FamilyId, movement: LedgerMovement) {
        self.movements.lock().await.push((family_id, movement));
    }

    fn check_fail(&self) -> Result<(), DomainError> {
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        Ok(())
    }
}

impl AccountSnapshotRepository for InMemorySnapshotRepo {
    async fn find_latest(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<Option<AccountBalanceSnapshot>, DomainError> {
        self.check_fail()?;
        Ok(self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| s.family_id() == family_id && s.account_id() == account_id)
            .max_by_key(|s| s.year_month())
            .cloned())
    }

    async fn find_latest_before(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: YearMonth,
    ) -> Result<Option<AccountBalanceSnapshot>, DomainError> {
        self.check_fail()?;
        Ok(self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| {
                s.family_id() == family_id
                    && s.account_id() == account_id
                    && s.year_month() < before_month
            })
            .max_by_key(|s| s.year_month())
            .cloned())
    }

    async fn list_for_account(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: Option<YearMonth>,
        fetch_limit: u32,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError> {
        self.check_fail()?;
        let mut rows: Vec<AccountBalanceSnapshot> = self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| {
                s.family_id() == family_id
                    && s.account_id() == account_id
                    && before_month.is_none_or(|m| s.year_month() < m)
            })
            .cloned()
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.year_month()));
        rows.truncate(fetch_limit as usize);
        Ok(rows)
    }

    async fn upsert(
        &self,
        snapshot: &AccountBalanceSnapshot,
    ) -> Result<AccountBalanceSnapshot, DomainError> {
        self.check_fail()?;
        let mut guard = self.snapshots.lock().await;
        if let Some(existing) = guard.iter_mut().find(|s| {
            s.account_id() == snapshot.account_id() && s.year_month() == snapshot.year_month()
        }) {
            if existing.family_id() != snapshot.family_id() {
                return Err(DomainError::InvariantViolation {
                    message: "Cross-tenant snapshot upsert rejected".to_owned(),
                });
            }
            let persisted = AccountBalanceSnapshot::reconstitute(AccountBalanceSnapshotParams {
                id: existing.id(),
                account_id: snapshot.account_id(),
                family_id: snapshot.family_id(),
                year_month: snapshot.year_month(),
                closing_balance: snapshot.closing_balance().clone(),
                as_of: snapshot.as_of(),
                computed_at: snapshot.computed_at(),
            });
            *existing = persisted.clone();
            Ok(persisted)
        } else {
            guard.push(snapshot.clone());
            Ok(snapshot.clone())
        }
    }

    async fn rebuild_forward<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        from_month: YearMonth,
        scope: RebuildScope,
        now: DateTime<Utc>,
        build: F,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
    where
        F: Fn(
                &PaymentAccount,
                YearMonth,
                YearMonth,
                &[LedgerMovement],
                DateTime<Utc>,
                DateTime<Utc>,
            ) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        self.check_fail()?;
        let account = self
            .accounts
            .lock()
            .await
            .iter()
            .find(|a| a.family_id() == family_id && a.id() == account_id)
            .cloned()
            .ok_or(DomainError::AccountNotFound { account_id })?;

        let existing: BTreeSet<YearMonth> = self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| s.family_id() == family_id && s.account_id() == account_id)
            .map(AccountBalanceSnapshot::year_month)
            .collect();
        let mut targets: BTreeSet<YearMonth> = existing
            .iter()
            .copied()
            .filter(|&month| month >= from_month)
            .collect();
        if scope == RebuildScope::CloseMonth {
            targets.insert(from_month);
        }
        let (Some(&first_month), Some(&last_month)) = (targets.first(), targets.last()) else {
            return Ok(Vec::new());
        };

        let as_of = now - WATERMARK_LAG;
        let through_eom = last_month.end_of_month_utc();
        let visible: Vec<LedgerMovement> = self
            .movements
            .lock()
            .await
            .iter()
            .filter(|(fam, m)| {
                *fam == family_id
                    && (m.source_account_id == Some(account_id)
                        || m.destination_account_id == Some(account_id))
                    && m.occurred_at <= through_eom
                    && m.created_at <= as_of
                    && m.deleted_at.is_none_or(|d| d > as_of)
            })
            .map(|(_, m)| m.clone())
            .collect();

        let (computed, _) = build(&account, first_month, last_month, &visible, as_of, now)?;
        let mut persisted = Vec::new();
        for snap in computed {
            if targets.contains(&snap.year_month()) {
                persisted.push(self.upsert(&snap).await?);
            }
        }
        Ok(persisted)
    }
}

impl InMemoryBalanceReader {
    pub fn with_movements(movements: Vec<(FamilyId, LedgerMovement)>) -> Self {
        Self {
            snapshots: Arc::new(Mutex::new(Vec::new())),
            movements: Mutex::new(movements),
            fail_all: None,
        }
    }

    pub fn with_snapshots_and_movements(
        snapshots: Arc<Mutex<Vec<AccountBalanceSnapshot>>>,
        movements: Vec<(FamilyId, LedgerMovement)>,
    ) -> Self {
        Self {
            snapshots,
            movements: Mutex::new(movements),
            fail_all: None,
        }
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            snapshots: Arc::new(Mutex::new(Vec::new())),
            movements: Mutex::new(Vec::new()),
            fail_all: Some(message.into()),
        }
    }

    pub async fn push_movement(&self, family_id: FamilyId, movement: LedgerMovement) {
        self.movements.lock().await.push((family_id, movement));
    }
}

impl AccountBalanceReader for InMemoryBalanceReader {
    async fn read_balance_inputs(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<BalanceInputs, DomainError> {
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        let latest_snapshot = self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| s.family_id() == family_id && s.account_id() == account_id)
            .max_by_key(|s| s.year_month())
            .cloned();

        let movements = self
            .movements
            .lock()
            .await
            .iter()
            .filter(|(fam, m)| {
                if *fam != family_id
                    || (m.source_account_id != Some(account_id)
                        && m.destination_account_id != Some(account_id))
                {
                    return false;
                }
                match &latest_snapshot {
                    None => m.deleted_at.is_none(),
                    Some(snap) => {
                        let cutoff = snap.year_month().end_of_month_utc();
                        let as_of = snap.as_of();
                        (m.deleted_at.is_none() && m.occurred_at > cutoff)
                            || (m.deleted_at.is_none()
                                && m.occurred_at <= cutoff
                                && m.created_at > as_of)
                            || (m.occurred_at <= cutoff
                                && m.created_at <= as_of
                                && m.deleted_at.is_some_and(|d| d > as_of))
                    }
                }
            })
            .map(|(_, m)| m.clone())
            .collect();

        Ok(BalanceInputs {
            latest_snapshot,
            movements,
        })
    }
}

pub fn test_app(
    repo: Arc<InMemoryAccountRepo>,
    membership: Arc<InMemoryMembershipReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    test_app_with_ledger(
        repo,
        Arc::new(InMemorySnapshotRepo::default()),
        Arc::new(InMemoryBalanceReader::default()),
        membership,
        spy,
    )
}

pub fn test_app_with_ledger(
    repo: Arc<InMemoryAccountRepo>,
    snapshot_repo: Arc<InMemorySnapshotRepo>,
    balance_reader: Arc<InMemoryBalanceReader>,
    membership: Arc<InMemoryMembershipReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    build_router(AppState::new(
        repo,
        snapshot_repo,
        balance_reader,
        membership,
        spy,
    ))
}

pub fn seed_snapshot(
    family_id: FamilyId,
    account_id: AccountId,
    ym: &str,
    closing: rust_decimal::Decimal,
    currency: &str,
    computed_at: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot> {
    seed_snapshot_with_as_of(
        family_id,
        account_id,
        ym,
        closing,
        currency,
        computed_at - WATERMARK_LAG,
        computed_at,
    )
}

pub fn seed_snapshot_with_as_of(
    family_id: FamilyId,
    account_id: AccountId,
    ym: &str,
    closing: rust_decimal::Decimal,
    currency: &str,
    as_of: DateTime<Utc>,
    computed_at: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot> {
    let curr = CurrencyCode::try_new(currency)?;
    Ok(AccountBalanceSnapshot::reconstitute(
        AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id,
            family_id,
            year_month: YearMonth::try_new(ym)?,
            closing_balance: SignedMoney::new(closing, curr),
            as_of,
            computed_at,
        },
    ))
}

pub fn seed_movement(
    occurred_at: DateTime<Utc>,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    amount: rust_decimal::Decimal,
    currency: &str,
    destination_amount: Option<(rust_decimal::Decimal, &str)>,
) -> Result<LedgerMovement> {
    seed_movement_with_lifecycle(
        occurred_at,
        occurred_at,
        None,
        source_account_id,
        destination_account_id,
        amount,
        currency,
        destination_amount,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn seed_movement_with_lifecycle(
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    amount: rust_decimal::Decimal,
    currency: &str,
    destination_amount: Option<(rust_decimal::Decimal, &str)>,
) -> Result<LedgerMovement> {
    let dest = destination_amount
        .map(|(amt, curr)| PositiveMoney::new(amt, CurrencyCode::try_new(curr)?))
        .transpose()?;
    Ok(LedgerMovement {
        occurred_at,
        created_at,
        deleted_at,
        source_account_id,
        destination_account_id,
        amount: PositiveMoney::new(amount, CurrencyCode::try_new(currency)?)?,
        destination_amount: dest,
    })
}

pub fn seed_account(
    family_id: FamilyId,
    owner: &TestActor,
    name: &str,
    kind: AccountKind,
    currency: &str,
    opening: rust_decimal::Decimal,
    credit_limit: Option<rust_decimal::Decimal>,
) -> Result<PaymentAccount> {
    let curr = CurrencyCode::try_new(currency)?;
    let limit = credit_limit
        .map(|amt| Money::new(amt, curr.clone()))
        .transpose()?;
    let (account, _) = PaymentAccount::register(RegisterAccountParams {
        family_id,
        caller_member_id: owner.member_id,
        caller_role: owner.role,
        caller_permissions: owner.permissions.clone(),
        owner_member_id: owner.member_id,
        name: AccountName::try_new(name)?,
        kind,
        currency: curr.clone(),
        opening_balance: SignedMoney::new(opening, curr),
        credit_limit: limit,
        last_four: Some(LastFour::try_new("4242")?),
        bank_name: Some(BankName::try_new("Test Bank")?),
        color: Some(HexColor::try_new("#1a2b3c")?),
        included_in_budget: true,
    })?;
    Ok(account)
}

pub fn soft_delete_seed(account: &mut PaymentAccount, owner: &TestActor) -> Result<()> {
    account.soft_delete(owner.member_id, owner.role, &owner.permissions)?;
    Ok(())
}

pub fn get_req(
    uri: &str,
    user_id: Option<UserId>,
    family_header: Option<&str>,
) -> Result<Request<Body>> {
    request_with_auth(Method::GET, uri, user_id, family_header, None)
}

pub fn post_req(
    uri: &str,
    user_id: UserId,
    family_header: &str,
    body: &str,
) -> Result<Request<Body>> {
    request_with_auth(
        Method::POST,
        uri,
        Some(user_id),
        Some(family_header),
        Some(body),
    )
}

pub fn put_req(
    uri: &str,
    user_id: UserId,
    family_header: &str,
    body: &str,
) -> Result<Request<Body>> {
    request_with_auth(
        Method::PUT,
        uri,
        Some(user_id),
        Some(family_header),
        Some(body),
    )
}

pub fn delete_req(uri: &str, user_id: UserId, family_header: &str) -> Result<Request<Body>> {
    request_with_auth(
        Method::DELETE,
        uri,
        Some(user_id),
        Some(family_header),
        None,
    )
}

pub fn request_with_auth(
    method: Method,
    uri: &str,
    user_id: Option<UserId>,
    family_header: Option<&str>,
    json_body: Option<&str>,
) -> Result<Request<Body>> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(fid) = family_header {
        builder = builder.header("x-family-id", fid);
    }
    let body = match json_body {
        Some(raw) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(raw.to_owned())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(body)?;
    if let Some(uid) = user_id {
        req.extensions_mut().insert(v2_jwt_context(uid));
    }
    Ok(req)
}

pub async fn send(app: Router, req: Request<Body>) -> Result<TestResponse> {
    let resp = app.oneshot(req).await?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = to_bytes(resp.into_body(), 64 * 1024).await?.to_vec();
    Ok(TestResponse {
        status,
        headers,
        body,
    })
}

pub async fn send_json(app: Router, req: Request<Body>) -> Result<(StatusCode, HeaderMap, Value)> {
    let resp = send(app, req).await?;
    let json = serde_json::from_slice(&resp.body)
        .with_context(|| format!("invalid JSON body for status {}", resp.status))?;
    Ok((resp.status, resp.headers, json))
}

pub async fn assert_problem(
    app: Router,
    req: Request<Body>,
    expected_status: StatusCode,
    expected_code: &str,
) -> Result<Value> {
    let (status, headers, body) = send_json(app, req).await?;
    anyhow::ensure!(
        status == expected_status,
        "expected {expected_status}, got {status} (body: {body})"
    );
    assert_security_headers(&headers)?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    anyhow::ensure!(
        content_type == Some("application/problem+json"),
        "expected application/problem+json, got {content_type:?}"
    );
    anyhow::ensure!(
        body["code"] == expected_code,
        "expected code {expected_code}, got {} (body: {body})",
        body["code"]
    );
    anyhow::ensure!(body["status"] == expected_status.as_u16());
    Ok(body)
}

pub fn assert_security_headers(headers: &HeaderMap) -> Result<()> {
    let nosniff = headers
        .get(header::X_CONTENT_TYPE_OPTIONS)
        .and_then(|v| v.to_str().ok());
    let cache = headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok());
    anyhow::ensure!(
        nosniff == Some("nosniff"),
        "missing nosniff header: {nosniff:?}"
    );
    anyhow::ensure!(
        cache == Some("no-store"),
        "missing no-store header: {cache:?}"
    );
    Ok(())
}

fn actor(role: Role, permissions: Vec<Permission>) -> TestActor {
    TestActor {
        user_id: UserId::new_v4(),
        member_id: MemberId::new_v4(),
        role,
        permissions,
    }
}

fn v2_jwt_context(sub: UserId) -> RequestContext {
    let claims = HashMap::from([
        ("sub".to_owned(), sub.to_string()),
        ("token_use".to_owned(), "access".to_owned()),
    ]);
    let mut jwt = ApiGatewayRequestAuthorizerJwtDescription::default();
    jwt.claims = claims;
    let mut authorizer = ApiGatewayRequestAuthorizer::default();
    authorizer.jwt = Some(jwt);
    let mut v2 = ApiGatewayV2httpRequestContext::default();
    v2.authorizer = Some(authorizer);
    RequestContext::ApiGatewayV2(v2)
}
