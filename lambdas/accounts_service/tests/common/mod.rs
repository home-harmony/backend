//! Shared Layer 2b HTTP test harness and in-memory fakes for `accounts_service`.
#![allow(dead_code)]

use std::{collections::HashMap, sync::Arc};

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
    accounts::{
        AccountBalanceSnapshot, AccountBalanceSnapshotParams, AccountKind, AccountName,
        AccountSnapshotRepository, BalanceInputs, BankName, LastFour, LedgerMovement,
        PaymentAccount, PaymentAccountRepository, RebuildInputs, RebuildScope,
        RegisterAccountParams, StaleSnapshotAccount, WATERMARK_LAG,
    },
    errors::DomainError,
    events::DomainEvent,
    family::{MemberAccess, MembershipReader},
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, GuestPermission, HexColor, MemberId,
        PositiveMoney, Role, SignedMoney, SnapshotId, Updated, UserId, YearMonth,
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
    pub permissions: Vec<GuestPermission>,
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

/// In-memory watermarked [`AccountSnapshotRepository`] fake (snapshots + ledger movements) for
/// Layer 2b Axum and snapshot service tests.
#[derive(Default)]
pub struct InMemorySnapshotRepo {
    snapshots: Mutex<Vec<AccountBalanceSnapshot>>,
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
            guest_view: actor(Role::Guest, vec![GuestPermission::ViewAllAccounts]),
            guest_manage: actor(Role::Guest, vec![GuestPermission::ManageOwnAccounts]),
            guest_both: actor(
                Role::Guest,
                vec![
                    GuestPermission::ViewAllAccounts,
                    GuestPermission::ManageOwnAccounts,
                ],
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
        Self::with_snapshots_and_movements(snapshots, Vec::new())
    }

    pub fn with_movements(movements: Vec<(FamilyId, LedgerMovement)>) -> Self {
        Self::with_snapshots_and_movements(Vec::new(), movements)
    }

    pub fn with_snapshots_and_movements(
        snapshots: Vec<AccountBalanceSnapshot>,
        movements: Vec<(FamilyId, LedgerMovement)>,
    ) -> Self {
        Self {
            snapshots: Mutex::new(snapshots),
            movements: Mutex::new(movements),
            fail_all: None,
        }
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            snapshots: Mutex::new(Vec::new()),
            movements: Mutex::new(Vec::new()),
            fail_all: Some(message.into()),
        }
    }

    pub async fn all_snapshots(&self) -> Vec<AccountBalanceSnapshot> {
        self.snapshots.lock().await.clone()
    }

    /// Appends a ledger movement (e.g. a backdated write recorded after a snapshot).
    pub async fn push_movement(&self, family_id: FamilyId, movement: LedgerMovement) {
        self.movements.lock().await.push((family_id, movement));
    }

    async fn account_movements(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Vec<LedgerMovement> {
        self.movements
            .lock()
            .await
            .iter()
            .filter(|(fam, m)| {
                *fam == family_id
                    && (m.source_account_id == Some(account_id)
                        || m.destination_account_id == Some(account_id))
            })
            .map(|(_, m)| m.clone())
            .collect()
    }

    async fn snapshot_months(&self, family_id: FamilyId, account_id: AccountId) -> Vec<YearMonth> {
        let mut months: Vec<YearMonth> = self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| s.family_id() == family_id && s.account_id() == account_id)
            .map(AccountBalanceSnapshot::year_month)
            .collect();
        months.sort();
        months
    }

    /// Upserts keeping the existing row id for `(account_id, year_month)` (`R6`).
    async fn upsert_keep_id(
        &self,
        snapshot: &AccountBalanceSnapshot,
    ) -> Result<AccountBalanceSnapshot, DomainError> {
        let mut guard = self.snapshots.lock().await;
        let existing = guard.iter_mut().find(|s| {
            s.account_id() == snapshot.account_id() && s.year_month() == snapshot.year_month()
        });
        let Some(existing) = existing else {
            guard.push(snapshot.clone());
            return Ok(snapshot.clone());
        };
        if existing.family_id() != snapshot.family_id() {
            return Err(DomainError::Internal {
                message: "Cross-tenant snapshot upsert rejected".to_owned(),
            });
        }
        *existing = AccountBalanceSnapshot::reconstitute(AccountBalanceSnapshotParams {
            id: existing.id(),
            account_id: snapshot.account_id(),
            family_id: snapshot.family_id(),
            year_month: snapshot.year_month(),
            closing_balance: snapshot.closing_balance().clone(),
            computed_at: snapshot.computed_at(),
            as_of: snapshot.as_of(),
        });
        Ok(existing.clone())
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
    async fn read_balance_inputs(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<BalanceInputs, DomainError> {
        self.check_fail()?;
        let latest_snapshot = self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| s.family_id() == family_id && s.account_id() == account_id)
            .max_by_key(|s| s.year_month())
            .cloned();
        let movements = self.account_movements(family_id, account_id).await;
        Ok(BalanceInputs {
            latest_snapshot,
            movements,
        })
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

    async fn rebuild_forward<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        scope: RebuildScope,
        now: DateTime<Utc>,
        build: F,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
    where
        F: Fn(&RebuildInputs) -> Result<Vec<AccountBalanceSnapshot>, DomainError> + Send + Sync,
    {
        self.check_fail()?;
        let months = self.snapshot_months(family_id, account_id).await;
        let Some((from_month, through_month)) = fake_target_range(scope, &months) else {
            return Ok(Vec::new());
        };
        let as_of = now - WATERMARK_LAG;
        let through = through_month.end_of_month_utc();
        let movements = self
            .account_movements(family_id, account_id)
            .await
            .into_iter()
            .filter(|m| {
                m.occurred_at <= through
                    && m.created_at <= as_of
                    && m.deleted_at.is_none_or(|d| d > as_of)
            })
            .collect();
        let built = build(&RebuildInputs {
            from_month,
            through_month,
            movements,
            as_of,
        })?;
        let mut persisted = Vec::with_capacity(built.len());
        for snapshot in &built {
            persisted.push(self.upsert_keep_id(snapshot).await?);
        }
        Ok(persisted)
    }

    async fn find_stale_accounts(
        &self,
        _now: DateTime<Utc>,
    ) -> Result<Vec<StaleSnapshotAccount>, DomainError> {
        self.check_fail()?;
        let snapshots = self.snapshots.lock().await.clone();
        let mut stale = Vec::new();
        for snap in snapshots.iter().filter(|s| is_latest(s, &snapshots)) {
            let cutoff = snap.year_month().end_of_month_utc();
            let as_of = snap.as_of();
            let earliest = self
                .account_movements(snap.family_id(), snap.account_id())
                .await
                .into_iter()
                .filter(|m| m.occurred_at <= cutoff)
                .filter(|m| m.created_at > as_of || m.deleted_at.is_some_and(|d| d > as_of))
                .map(|m| m.occurred_at)
                .min();
            if let Some(occurred_at) = earliest {
                stale.push(StaleSnapshotAccount {
                    family_id: snap.family_id(),
                    account_id: snap.account_id(),
                    from_month: YearMonth::from_utc(occurred_at)?,
                });
            }
        }
        Ok(stale)
    }

    async fn list_active_account_keys(&self) -> Result<Vec<(FamilyId, AccountId)>, DomainError> {
        self.check_fail()?;
        let mut keys: Vec<(FamilyId, AccountId)> = self
            .snapshots
            .lock()
            .await
            .iter()
            .map(|s| (s.family_id(), s.account_id()))
            .collect();
        keys.sort_by_key(|(f, a)| (f.into_inner(), a.into_inner()));
        keys.dedup();
        Ok(keys)
    }
}

fn is_latest(snap: &AccountBalanceSnapshot, all: &[AccountBalanceSnapshot]) -> bool {
    !all.iter().any(|other| {
        other.family_id() == snap.family_id()
            && other.account_id() == snap.account_id()
            && other.year_month() > snap.year_month()
    })
}

/// Mirrors the repository's `D6` month selection.
fn fake_target_range(
    scope: RebuildScope,
    existing: &[YearMonth],
) -> Option<(YearMonth, YearMonth)> {
    let latest = existing.last().copied();
    match scope {
        RebuildScope::CloseMonth(month) => Some((month, latest.map_or(month, |l| l.max(month)))),
        RebuildScope::FromMonth(month) => {
            let from = month.max(*existing.first()?);
            let latest = latest?;
            (from <= latest).then_some((from, latest))
        }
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
        membership,
        spy,
    )
}

pub fn test_app_with_ledger(
    repo: Arc<InMemoryAccountRepo>,
    snapshot_repo: Arc<InMemorySnapshotRepo>,
    membership: Arc<InMemoryMembershipReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    build_router(AppState::new(repo, snapshot_repo, membership, spy))
}

/// Seeds a snapshot whose watermark `as_of` equals `computed_at`.
pub fn seed_snapshot(
    family_id: FamilyId,
    account_id: AccountId,
    ym: &str,
    closing: rust_decimal::Decimal,
    currency: &str,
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
            computed_at,
            as_of: computed_at,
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
    let dest = destination_amount
        .map(|(amt, curr)| PositiveMoney::new(amt, CurrencyCode::try_new(curr)?))
        .transpose()?;
    Ok(LedgerMovement {
        occurred_at,
        created_at: occurred_at,
        deleted_at: None,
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
        .map(|amt| PositiveMoney::new(amt, curr.clone()))
        .transpose()?;
    let (account, _) = PaymentAccount::register(RegisterAccountParams {
        family_id,
        actor: FamilyActor::new(owner.member_id, owner.role, &owner.permissions),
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
    account.soft_delete(FamilyActor::new(
        owner.member_id,
        owner.role,
        &owner.permissions,
    ))?;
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

fn actor(role: Role, permissions: Vec<GuestPermission>) -> TestActor {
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
