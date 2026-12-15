//! Shared Layer 2b HTTP test harness and in-memory fakes for `planning_service`.
#![allow(dead_code)]

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use lambda_http::{
    aws_lambda_events::apigw::{
        ApiGatewayRequestAuthorizer, ApiGatewayRequestAuthorizerJwtDescription,
        ApiGatewayV2httpRequestContext,
    },
    request::RequestContext,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    family::{MemberAccess, MembershipReader},
    ledger::{AccountAccess, AccountAccessReader},
    planning::{
        ContributionIdempotencyPayload, ContributionListFilter, ContributionSweepClaim,
        GoalContribution, GoalContributionParams, GoalName, GoalStatus, PlanningError,
        RecordContributionOutcome, SavingsGoal, SavingsGoalParams, SavingsGoalRepository,
    },
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, GoalContributionId, GoalId, GuestPermission, MemberId,
        NonNegativeMoney, PositiveMoney, Role, TransactionId, Updated, UserId,
    },
};
use infrastructure::events::SpyPublisher;
use planning_service::{AppState, build_router};

/// `now` of the spec defaults: `2026-12-14T10:00:00Z`.
pub fn spec_now() -> Result<DateTime<Utc>> {
    utc(2026, 12, 14, 10, 0)
}

pub fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32) -> Result<DateTime<Utc>> {
    Utc.with_ymd_and_hms(y, m, d, h, mi, 0)
        .single()
        .context("invalid UTC timestamp")
}

pub fn date(y: i32, m: u32, d: u32) -> Result<NaiveDate> {
    NaiveDate::from_ymd_opt(y, m, d).context("invalid date")
}

pub fn pos_money(amount: &str, currency: &str) -> Result<PositiveMoney> {
    Ok(PositiveMoney::new(
        amount.parse()?,
        CurrencyCode::try_new(currency)?,
    )?)
}

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct TestActor {
    pub user_id: UserId,
    pub member_id: MemberId,
    pub role: Role,
    pub permissions: Vec<GuestPermission>,
}

/// Family `F` matching the `savings-goals.md` fixture, plus family `F2` with its own owner.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub family_id: FamilyId,
    pub other_family_id: FamilyId,
    pub owner: TestActor,
    pub member: TestActor,
    pub member2: TestActor,
    pub child: TestActor,
    pub guest_view: TestActor,
    pub guest_none: TestActor,
    pub guest_all_grantable: TestActor,
    pub other_owner: TestActor,
    pub a_eur: AccountAccess,
    pub g_eur: AccountAccess,
    pub c_eur: AccountAccess,
    pub a_mdl: AccountAccess,
    pub d_eur: AccountAccess,
}

impl Fixture {
    pub fn new() -> Result<Self> {
        let owner = actor(Role::Owner, vec![]);
        let member = actor(Role::Member, vec![]);
        let child = actor(Role::Child, vec![]);
        Ok(Self {
            family_id: FamilyId::new_v4(),
            other_family_id: FamilyId::new_v4(),
            a_eur: account(member.member_id, "EUR", false)?,
            g_eur: account(owner.member_id, "EUR", false)?,
            c_eur: account(child.member_id, "EUR", false)?,
            a_mdl: account(member.member_id, "MDL", false)?,
            d_eur: account(member.member_id, "EUR", true)?,
            owner,
            member,
            member2: actor(Role::Member, vec![]),
            child,
            guest_view: actor(Role::Guest, vec![GuestPermission::ViewGoals]),
            guest_none: actor(
                Role::Guest,
                vec![GuestPermission::ViewBudget, GuestPermission::ViewLoans],
            ),
            guest_all_grantable: actor(
                Role::Guest,
                vec![
                    GuestPermission::ViewGoals,
                    GuestPermission::ViewAllTransactions,
                    GuestPermission::RecordAnyTransaction,
                    GuestPermission::RecordOwnTransactions,
                    GuestPermission::ManageOwnAccounts,
                    GuestPermission::ViewBudget,
                    GuestPermission::ViewLoans,
                    GuestPermission::ViewRecurring,
                ],
            ),
            other_owner: actor(Role::Owner, vec![]),
        })
    }

    pub fn fid(&self) -> String {
        self.family_id.to_string()
    }

    pub fn other_fid(&self) -> String {
        self.other_family_id.to_string()
    }

    pub fn membership(&self) -> InMemoryMembershipReader {
        let mut members: Vec<(FamilyId, TestActor)> = [
            &self.owner,
            &self.member,
            &self.member2,
            &self.child,
            &self.guest_view,
            &self.guest_none,
            &self.guest_all_grantable,
        ]
        .into_iter()
        .map(|a| (self.family_id, a.clone()))
        .collect();
        members.push((self.other_family_id, self.other_owner.clone()));
        InMemoryMembershipReader {
            members: Mutex::new(members),
        }
    }

    pub fn world(&self) -> InMemoryWorld {
        InMemoryWorld {
            accounts: Mutex::new(vec![
                (self.family_id, self.a_eur.clone()),
                (self.family_id, self.g_eur.clone()),
                (self.family_id, self.c_eur.clone()),
                (self.family_id, self.a_mdl.clone()),
                (self.family_id, self.d_eur.clone()),
            ]),
            ..InMemoryWorld::default()
        }
    }

    pub fn app(
        &self,
        world: &Arc<InMemoryWorld>,
        spy: &Arc<SpyPublisher>,
        now: DateTime<Utc>,
    ) -> Router {
        test_app(world, Arc::new(self.membership()), spy, now)
    }
}

pub fn actor(role: Role, permissions: Vec<GuestPermission>) -> TestActor {
    TestActor {
        user_id: UserId::new_v4(),
        member_id: MemberId::new_v4(),
        role,
        permissions,
    }
}

pub fn account(owner: MemberId, currency: &str, is_deleted: bool) -> Result<AccountAccess> {
    Ok(AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: owner,
        kind: AccountKind::BankAccount,
        currency: CurrencyCode::try_new(currency)?,
        is_deleted,
    })
}

pub struct SeedGoal {
    pub family_id: FamilyId,
    pub name: &'static str,
    pub target_amount: PositiveMoney,
    pub target_date: Option<NaiveDate>,
    pub linked_account_id: Option<AccountId>,
    pub status: GoalStatus,
    pub created_at: DateTime<Utc>,
}

impl SeedGoal {
    /// `G1`: "Summer trip", 1200.00 EUR, target_date 2027-06-01, linked `g_eur`, created `2026-12-01`.
    pub fn g1(fx: &Fixture) -> Result<Self> {
        Ok(Self {
            family_id: fx.family_id,
            name: "Summer trip",
            target_amount: pos_money("1200.00", "EUR")?,
            target_date: Some(date(2027, 6, 1)?),
            linked_account_id: Some(fx.g_eur.account_id),
            status: GoalStatus::InProgress,
            created_at: utc(2026, 12, 1, 9, 0)?,
        })
    }

    pub fn build(self) -> Result<SavingsGoal> {
        Ok(SavingsGoal::reconstitute(SavingsGoalParams {
            id: GoalId::new_v4(),
            family_id: self.family_id,
            name: GoalName::try_new(self.name)?,
            target_amount: self.target_amount,
            target_date: self.target_date,
            linked_account_id: self.linked_account_id,
            color: None,
            icon: None,
            status: self.status,
            created_at: self.created_at,
            deleted_at: None,
        }))
    }
}

#[derive(Default)]
pub struct InMemoryWorld {
    pub goals: Mutex<Vec<SavingsGoal>>,
    pub contributions: Mutex<Vec<GoalContribution>>,
    pub accounts: Mutex<Vec<(FamilyId, AccountAccess)>>,
}

impl InMemoryWorld {
    pub async fn seed_goal(&self, seed: SeedGoal) -> Result<GoalId> {
        let goal = seed.build()?;
        let id = goal.id();
        self.goals.lock().await.push(goal);
        Ok(id)
    }

    pub async fn seed_contribution(&self, entry: GoalContribution) {
        self.contributions.lock().await.push(entry);
    }

    pub async fn mark_account_deleted(&self, family_id: FamilyId, account_id: AccountId) {
        let mut accounts = self.accounts.lock().await;
        if let Some((_, acc)) = accounts
            .iter_mut()
            .find(|(fid, acc)| *fid == family_id && acc.account_id == account_id)
        {
            acc.is_deleted = true;
        }
    }

    fn not_found(goal_id: GoalId) -> DomainError {
        PlanningError::GoalNotFound { goal_id }.into()
    }

    fn current_saved_for(
        contributions: &[GoalContribution],
        family_id: FamilyId,
        goal: &SavingsGoal,
    ) -> NonNegativeMoney {
        let sum: Decimal = contributions
            .iter()
            .filter(|c| c.family_id() == family_id && c.goal_id() == goal.id() && !c.is_reversed())
            .map(|c| c.amount().amount())
            .sum();
        NonNegativeMoney::new(sum, goal.currency().clone())
            .unwrap_or_else(|_| NonNegativeMoney::zero(goal.currency().clone()))
    }

    async fn find_account(&self, family_id: FamilyId, id: AccountId) -> Option<AccountAccess> {
        self.accounts
            .lock()
            .await
            .iter()
            .find(|(fid, a)| *fid == family_id && a.account_id == id)
            .map(|(_, a)| a.clone())
    }
}

impl SavingsGoalRepository for InMemoryWorld {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        id: GoalId,
    ) -> Result<Option<SavingsGoal>, DomainError> {
        Ok(self
            .goals
            .lock()
            .await
            .iter()
            .find(|g| g.family_id() == family_id && g.id() == id)
            .cloned())
    }

    async fn find_with_saved(
        &self,
        family_id: FamilyId,
        id: GoalId,
    ) -> Result<Option<(SavingsGoal, NonNegativeMoney)>, DomainError> {
        let goals = self.goals.lock().await;
        let contributions = self.contributions.lock().await;
        let Some(goal) = goals
            .iter()
            .find(|g| g.family_id() == family_id && g.id() == id && !g.is_deleted())
        else {
            return Ok(None);
        };
        let saved = Self::current_saved_for(&contributions, family_id, goal);
        Ok(Some((goal.clone(), saved)))
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
    ) -> Result<Vec<(SavingsGoal, NonNegativeMoney)>, DomainError> {
        let goals = self.goals.lock().await;
        let contributions = self.contributions.lock().await;
        let mut rows: Vec<SavingsGoal> = goals
            .iter()
            .filter(|g| g.family_id() == family_id && !g.is_deleted())
            .cloned()
            .collect();
        rows.sort_by_key(|g| (g.created_at(), g.id().into_inner()));
        Ok(rows
            .into_iter()
            .map(|g| {
                let saved = Self::current_saved_for(&contributions, family_id, &g);
                (g, saved)
            })
            .collect())
    }

    async fn insert_new(&self, goal: &SavingsGoal) -> Result<(), DomainError> {
        self.goals.lock().await.push(goal.clone());
        Ok(())
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut SavingsGoal, &NonNegativeMoney) -> Result<(T, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let mut goals = self.goals.lock().await;
        let contributions = self.contributions.lock().await;
        let stored = goals
            .iter_mut()
            .find(|g| g.family_id() == family_id && g.id() == id)
            .ok_or_else(|| Self::not_found(id))?;
        let current_saved = Self::current_saved_for(&contributions, family_id, stored);
        let mut working = stored.clone();
        let (value, events) = op(&mut working, &current_saved)?;
        *stored = working;
        Ok(Updated { value, events })
    }

    async fn record_contribution<F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        idempotency_key: Uuid,
        expected: &ContributionIdempotencyPayload,
        op: F,
    ) -> Result<(RecordContributionOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut SavingsGoal,
                &NonNegativeMoney,
                Option<&AccountAccess>,
                Option<&AccountAccess>,
            ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let mut contributions = self.contributions.lock().await;
        if let Some(stored) = contributions
            .iter()
            .find(|c| c.family_id() == family_id && c.idempotency_key() == idempotency_key)
        {
            stored.verify_idempotent_replay(expected)?;
            return Ok((
                RecordContributionOutcome::Replayed(stored.clone()),
                Vec::new(),
            ));
        }
        let mut goals = self.goals.lock().await;
        let stored_goal = goals
            .iter_mut()
            .find(|g| g.family_id() == family_id && g.id() == id)
            .ok_or_else(|| Self::not_found(id))?;
        let saved = Self::current_saved_for(&contributions, family_id, stored_goal);
        let source = match expected.source_account_id {
            Some(src) => self.find_account(family_id, src).await,
            None => None,
        };
        let destination = match stored_goal.linked_account_id() {
            Some(dst) => self.find_account(family_id, dst).await,
            None => None,
        };
        let mut working = stored_goal.clone();
        let (contribution, events) =
            op(&mut working, &saved, source.as_ref(), destination.as_ref())?;
        *stored_goal = working;
        contributions.push(contribution.clone());
        Ok((RecordContributionOutcome::Created(contribution), events))
    }

    async fn reverse_contribution<F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        contribution_id: GoalContributionId,
        op: F,
    ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut SavingsGoal,
                &NonNegativeMoney,
                Option<GoalContributionId>,
                &mut GoalContribution,
                Option<&AccountAccess>,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        let mut contributions = self.contributions.lock().await;
        let mut goals = self.goals.lock().await;
        let stored_goal = goals
            .iter_mut()
            .find(|g| g.family_id() == family_id && g.id() == id)
            .ok_or_else(|| Self::not_found(id))?;
        let saved = Self::current_saved_for(&contributions, family_id, stored_goal);
        let latest = contributions
            .iter()
            .filter(|c| c.family_id() == family_id && c.goal_id() == id && !c.is_reversed())
            .map(GoalContribution::id)
            .max_by_key(|cid| cid.into_inner());
        let stored_c = contributions
            .iter_mut()
            .find(|c| c.family_id() == family_id && c.goal_id() == id && c.id() == contribution_id)
            .ok_or(DomainError::Planning(
                PlanningError::GoalContributionNotFound { contribution_id },
            ))?;
        let source = match stored_c.source_account_id() {
            Some(src) => self.find_account(family_id, src).await,
            None => None,
        };
        let mut goal = stored_goal.clone();
        let mut entry = stored_c.clone();
        let events = op(&mut goal, &saved, latest, &mut entry, source.as_ref())?;
        *stored_goal = goal;
        *stored_c = entry.clone();
        Ok((entry, events))
    }

    async fn list_contributions_keyset(
        &self,
        family_id: FamilyId,
        id: GoalId,
        filter: ContributionListFilter,
    ) -> Result<Vec<GoalContribution>, DomainError> {
        let mut rows: Vec<GoalContribution> = self
            .contributions
            .lock()
            .await
            .iter()
            .filter(|c| {
                c.family_id() == family_id
                    && c.goal_id() == id
                    && filter
                        .cursor
                        .is_none_or(|cursor| c.id().into_inner() < cursor.into_inner())
            })
            .cloned()
            .collect();
        rows.sort_by_key(|c| std::cmp::Reverse(c.id().into_inner()));
        rows.truncate(filter.fetch_limit as usize);
        Ok(rows)
    }

    async fn link_contribution_transaction(
        &self,
        family_id: FamilyId,
        contribution_id: GoalContributionId,
        transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        let mut list = self.contributions.lock().await;
        if let Some(entry) = list
            .iter_mut()
            .find(|c| c.family_id() == family_id && c.id() == contribution_id)
            && entry.linked_transaction_id().is_none()
        {
            *entry =
                rebuild_contribution(entry, Some(transaction_id), entry.reversal_transaction_id());
        }
        Ok(())
    }

    async fn link_contribution_reversal_transaction(
        &self,
        family_id: FamilyId,
        contribution_id: GoalContributionId,
        reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        let mut list = self.contributions.lock().await;
        if let Some(entry) = list
            .iter_mut()
            .find(|c| c.family_id() == family_id && c.id() == contribution_id)
            && entry.reversal_transaction_id().is_none()
        {
            *entry = rebuild_contribution(
                entry,
                entry.linked_transaction_id(),
                Some(reversal_transaction_id),
            );
        }
        Ok(())
    }

    async fn claim_pending_ledgerization(
        &self,
        _now: DateTime<Utc>,
        _older_than: DateTime<Utc>,
        _limit: u32,
    ) -> Result<ContributionSweepClaim, DomainError> {
        Ok(ContributionSweepClaim::default())
    }
}

fn rebuild_contribution(
    c: &GoalContribution,
    linked_transaction_id: Option<TransactionId>,
    reversal_transaction_id: Option<TransactionId>,
) -> GoalContribution {
    GoalContribution::reconstitute(GoalContributionParams {
        id: c.id(),
        goal_id: c.goal_id(),
        family_id: c.family_id(),
        amount: c.amount().clone(),
        contributed_date: c.contributed_date(),
        source_account_id: c.source_account_id(),
        destination_account_id: c.destination_account_id(),
        recorded_by: c.recorded_by(),
        note: c.note().cloned(),
        linked_transaction_id,
        idempotency_key: c.idempotency_key(),
        created_at: c.created_at(),
        reversed_at: c.reversed_at(),
        reversed_by: c.reversed_by(),
        reversal_transaction_id,
        ledger_attempts: 0,
        ledger_failed_at: c.ledger_failed_at(),
    })
}

impl AccountAccessReader for InMemoryWorld {
    async fn find_account_access(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<Option<AccountAccess>, DomainError> {
        Ok(self.find_account(family_id, account_id).await)
    }
}

pub struct InMemoryMembershipReader {
    members: Mutex<Vec<(FamilyId, TestActor)>>,
}

impl MembershipReader for InMemoryMembershipReader {
    async fn find_active_membership(
        &self,
        family_id: FamilyId,
        user_id: UserId,
    ) -> Result<Option<MemberAccess>, DomainError> {
        Ok(self
            .members
            .lock()
            .await
            .iter()
            .find(|(fid, a)| *fid == family_id && a.user_id == user_id)
            .map(|(_, a)| MemberAccess {
                member_id: a.member_id,
                role: a.role,
                permissions: a.permissions.clone(),
            }))
    }

    async fn is_active_member(
        &self,
        family_id: FamilyId,
        member_id: MemberId,
    ) -> Result<bool, DomainError> {
        Ok(self
            .members
            .lock()
            .await
            .iter()
            .any(|(fid, a)| *fid == family_id && a.member_id == member_id))
    }
}

pub fn test_app(
    world: &Arc<InMemoryWorld>,
    membership: Arc<InMemoryMembershipReader>,
    spy: &Arc<SpyPublisher>,
    now: DateTime<Utc>,
) -> Router {
    build_router(
        AppState::new(
            Arc::clone(world),
            Arc::clone(world),
            membership,
            Arc::clone(spy),
        )
        .with_clock(Arc::new(move || now)),
    )
}

pub fn get_req(uri: &str, user_id: UserId, family: &str) -> Result<Request<Body>> {
    request(Method::GET, uri, user_id, family, None)
}

pub fn post_req(uri: &str, user_id: UserId, family: &str, body: &Value) -> Result<Request<Body>> {
    request(Method::POST, uri, user_id, family, Some(body))
}

pub fn put_req(uri: &str, user_id: UserId, family: &str, body: &Value) -> Result<Request<Body>> {
    request(Method::PUT, uri, user_id, family, Some(body))
}

pub fn delete_req(uri: &str, user_id: UserId, family: &str) -> Result<Request<Body>> {
    request(Method::DELETE, uri, user_id, family, None)
}

pub fn contribute_req(
    goal_id: GoalId,
    user_id: UserId,
    family: &str,
    key: Uuid,
    body: &Value,
) -> Result<Request<Body>> {
    let mut body = body.clone();
    body["idempotency_key"] = json!(key);
    request(
        Method::POST,
        &format!("/goals/{goal_id}/contributions"),
        user_id,
        family,
        Some(&body),
    )
}

pub fn reverse_req(
    goal_id: GoalId,
    contribution_id: &str,
    user_id: UserId,
    family: &str,
) -> Result<Request<Body>> {
    request(
        Method::POST,
        &format!("/goals/{goal_id}/contributions/{contribution_id}/reverse"),
        user_id,
        family,
        None,
    )
}

pub fn raw_request(
    method: Method,
    uri: &str,
    user_id: UserId,
    family: &str,
    body: Option<&str>,
) -> Result<Request<Body>> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-family-id", family);
    let body = match body {
        Some(raw) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(raw.to_owned())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(body)?;
    req.extensions_mut().insert(v2_jwt_context(user_id));
    Ok(req)
}

fn request(
    method: Method,
    uri: &str,
    user_id: UserId,
    family: &str,
    body: Option<&Value>,
) -> Result<Request<Body>> {
    let body = body.map(Value::to_string);
    raw_request(method, uri, user_id, family, body.as_deref())
}

pub async fn send(app: Router, req: Request<Body>) -> Result<TestResponse> {
    let resp = app.oneshot(req).await?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = to_bytes(resp.into_body(), 1024 * 1024).await?.to_vec();
    Ok(TestResponse {
        status,
        headers,
        body,
    })
}

pub async fn send_json(app: Router, req: Request<Body>) -> Result<(StatusCode, Value)> {
    let resp = send(app, req).await?;
    let json = serde_json::from_slice(&resp.body)
        .with_context(|| format!("invalid JSON body for status {}", resp.status))?;
    Ok((resp.status, json))
}

pub async fn assert_problem(
    app: Router,
    req: Request<Body>,
    expected_status: StatusCode,
    expected_code: &str,
) -> Result<Value> {
    let resp = send(app, req).await?;
    let body: Value = serde_json::from_slice(&resp.body)
        .with_context(|| format!("invalid JSON body for status {}", resp.status))?;
    anyhow::ensure!(
        resp.status == expected_status,
        "expected {expected_status}, got {} (body: {body})",
        resp.status
    );
    let content_type = resp
        .headers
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
    Ok(body)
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
