//! Shared Layer 2b HTTP test harness and in-memory fakes for `recurring_service`.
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
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    family::{MemberAccess, MembershipReader},
    ledger::{
        AccountAccess, AccountAccessReader, Category, CategoryKind, CategoryName, CategoryParams,
        CategoryRepository,
    },
    recurring::{
        LinkedLoanView, LoanLinkReader, PaymentFrequency, RawDueDay, RawFrequencyConfig,
        RecordIdempotencyPayload, RecordListFilter, RecordPaymentOutcome, RecordSweepClaim,
        RecurringError, RecurringKind, RecurringListFilter, RecurringName, RecurringPayment,
        RecurringPaymentParams, RecurringPaymentRecord, RecurringPaymentRecordParams,
        RecurringPaymentRepository, Schedule,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyId, GuestPermission, LoanId, MemberId,
        PositiveMoney, RecurringPaymentId, RecurringPaymentRecordId, Role, TransactionId, Updated,
        UserId,
    },
};
use infrastructure::events::SpyPublisher;
use recurring_service::{AppState, build_router};

/// `now` of the spec defaults: `2026-12-14T10:00:00Z`.
pub fn spec_now() -> Result<DateTime<Utc>> {
    utc(2026, 12, 14, 10, 0)
}

/// `y-m-d h:mi:00` UTC.
pub fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32) -> Result<DateTime<Utc>> {
    Utc.with_ymd_and_hms(y, m, d, h, mi, 0)
        .single()
        .context("invalid UTC timestamp")
}

pub fn date(y: i32, m: u32, d: u32) -> Result<NaiveDate> {
    NaiveDate::from_ymd_opt(y, m, d).context("invalid date")
}

pub fn money(amount: &str, currency: &str) -> Result<PositiveMoney> {
    Ok(PositiveMoney::new(
        amount.parse()?,
        CurrencyCode::try_new(currency)?,
    )?)
}

/// Captured HTTP response metadata and body bytes.
pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

/// An authenticated test actor.
#[derive(Debug, Clone)]
pub struct TestActor {
    pub user_id: UserId,
    pub member_id: MemberId,
    pub role: Role,
    pub permissions: Vec<GuestPermission>,
}

/// Family `F` with the callers of the `RC-32` matrix, plus family `F2` with its own owner.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub family_id: FamilyId,
    pub other_family_id: FamilyId,
    pub owner: TestActor,
    /// `M1`: owns the payment account `A`.
    pub member: TestActor,
    /// `M2`: does not own `A`.
    pub member2: TestActor,
    pub child: TestActor,
    pub guest_view: TestActor,
    pub guest_none: TestActor,
    pub guest_view_record_any: TestActor,
    pub other_owner: TestActor,
    /// Payment account `A` (`MDL`, active, owned by `M1`, family `F`).
    pub account: AccountAccess,
    /// System expense category `C` ("Utilities").
    pub category: Category,
}

impl Fixture {
    pub fn new() -> Result<Self> {
        let member = actor(Role::Member, vec![]);
        Ok(Self {
            family_id: FamilyId::new_v4(),
            other_family_id: FamilyId::new_v4(),
            owner: actor(Role::Owner, vec![]),
            account: account(member.member_id, "MDL", false)?,
            member,
            member2: actor(Role::Member, vec![]),
            child: actor(Role::Child, vec![]),
            guest_view: actor(Role::Guest, vec![GuestPermission::ViewRecurring]),
            guest_none: actor(Role::Guest, vec![]),
            guest_view_record_any: actor(
                Role::Guest,
                vec![
                    GuestPermission::ViewRecurring,
                    GuestPermission::RecordAnyTransaction,
                ],
            ),
            other_owner: actor(Role::Owner, vec![]),
            category: category(None, "Utilities", CategoryKind::Expense, false)?,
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
            &self.guest_view_record_any,
        ]
        .into_iter()
        .map(|a| (self.family_id, a.clone()))
        .collect();
        members.push((self.other_family_id, self.other_owner.clone()));
        InMemoryMembershipReader {
            members: Mutex::new(members),
        }
    }

    /// A world holding `A` and `C` for family `F`.
    pub fn world(&self) -> InMemoryWorld {
        InMemoryWorld {
            accounts: Mutex::new(vec![(self.family_id, self.account.clone())]),
            categories: Mutex::new(vec![self.category.clone()]),
            ..InMemoryWorld::default()
        }
    }

    /// The app for this fixture at `now`.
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

pub fn category(
    family_id: Option<FamilyId>,
    name: &str,
    kind: CategoryKind,
    is_deleted: bool,
) -> Result<Category> {
    Ok(Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id,
        name: CategoryName::try_new(name)?,
        kind,
        icon: None,
        color: None,
        deleted_at: is_deleted.then(Utc::now),
    }))
}

/// A stored item, for seeding state the API cannot produce directly.
pub struct SeedItem {
    pub family_id: FamilyId,
    pub name: &'static str,
    pub kind: RecurringKind,
    pub amount: PositiveMoney,
    pub schedule: Schedule,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    pub linked_loan_id: Option<LoanId>,
    pub next_due_date: Option<NaiveDate>,
    pub is_active: bool,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

impl SeedItem {
    /// The payment-records default item `R`: `Utility`, `Monthly 15`, `450.00 MDL`, account `A`,
    /// category `C`, created `2026-11-20T09:00:00Z`, `next_due_date = 2026-12-15`, active.
    pub fn defaults(fx: &Fixture) -> Result<Self> {
        Ok(Self {
            family_id: fx.family_id,
            name: "Electricity",
            kind: RecurringKind::Utility,
            amount: money("450.00", "MDL")?,
            schedule: monthly(15)?,
            payment_account_id: fx.account.account_id,
            category_id: fx.category.id(),
            linked_loan_id: None,
            next_due_date: Some(date(2026, 12, 15)?),
            is_active: true,
            created_at: utc(2026, 11, 20, 9, 0)?,
            deleted_at: None,
        })
    }

    pub fn build(self) -> Result<RecurringPayment> {
        Ok(RecurringPayment::reconstitute(RecurringPaymentParams {
            id: RecurringPaymentId::new_v4(),
            family_id: self.family_id,
            name: RecurringName::try_new(self.name)?,
            kind: self.kind,
            amount: self.amount,
            is_variable_amount: true,
            schedule: self.schedule,
            payment_account_id: self.payment_account_id,
            category_id: self.category_id,
            linked_loan_id: self.linked_loan_id,
            next_due_date: self.next_due_date,
            is_active: self.is_active,
            notes: None,
            created_at: self.created_at,
            deleted_at: self.deleted_at,
        }))
    }
}

pub fn monthly(due_day: i64) -> Result<Schedule> {
    Ok(Schedule::try_new(
        PaymentFrequency::Monthly,
        Some(RawFrequencyConfig {
            due_day: Some(RawDueDay::Number(due_day)),
            anchor_month: None,
        }),
    )?)
}

pub fn irregular() -> Result<Schedule> {
    Ok(Schedule::try_new(PaymentFrequency::Irregular, None)?)
}

// ─── In-memory world: items, records, accounts, categories, loans ───────────────

/// One fake behind every data port of the service (`R`, `A`, `C`, `L`).
#[derive(Default)]
pub struct InMemoryWorld {
    items: Mutex<Vec<RecurringPayment>>,
    records: Mutex<Vec<RecurringPaymentRecord>>,
    accounts: Mutex<Vec<(FamilyId, AccountAccess)>>,
    categories: Mutex<Vec<Category>>,
    loans: Mutex<Vec<LinkedLoanView>>,
}

impl InMemoryWorld {
    /// Stores `item` built from a [`SeedItem`].
    pub async fn seed(&self, item: SeedItem) -> Result<RecurringPaymentId> {
        Ok(self.add_item(item.build()?).await)
    }

    pub async fn add_account(&self, family_id: FamilyId, account: AccountAccess) {
        self.accounts.lock().await.push((family_id, account));
    }

    pub async fn add_category(&self, category: Category) {
        self.categories.lock().await.push(category);
    }

    pub async fn add_loan(&self, loan: LinkedLoanView) {
        self.loans.lock().await.push(loan);
    }

    pub async fn add_item(&self, item: RecurringPayment) -> RecurringPaymentId {
        let id = item.id();
        self.items.lock().await.push(item);
        id
    }

    /// Marks account `account_id` soft-deleted.
    pub async fn delete_account(&self, account_id: AccountId) {
        for (_, account) in self.accounts.lock().await.iter_mut() {
            if account.account_id == account_id {
                account.is_deleted = true;
            }
        }
    }

    /// Marks category `category_id` soft-deleted.
    pub async fn delete_category(&self, category_id: CategoryId) {
        let mut categories = self.categories.lock().await;
        for category in categories.iter_mut() {
            if category.id() == category_id {
                *category = Category::reconstitute(CategoryParams {
                    id: category.id(),
                    family_id: category.family_id(),
                    name: category.name().clone(),
                    kind: category.kind(),
                    icon: None,
                    color: None,
                    deleted_at: Some(Utc::now()),
                });
            }
        }
    }

    pub async fn item(&self, id: RecurringPaymentId) -> Option<RecurringPayment> {
        self.items
            .lock()
            .await
            .iter()
            .find(|i| i.id() == id)
            .cloned()
    }

    pub async fn item_count(&self) -> usize {
        self.items.lock().await.len()
    }

    pub async fn records_of(&self, id: RecurringPaymentId) -> Vec<RecurringPaymentRecord> {
        self.records
            .lock()
            .await
            .iter()
            .filter(|r| r.recurring_payment_id() == id)
            .cloned()
            .collect()
    }

    async fn find_account(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Option<AccountAccess> {
        self.accounts
            .lock()
            .await
            .iter()
            .find(|(fid, a)| *fid == family_id && a.account_id == account_id)
            .map(|(_, a)| a.clone())
    }

    async fn find_category(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
    ) -> Option<Category> {
        self.categories
            .lock()
            .await
            .iter()
            .find(|c| c.id() == category_id && c.family_id().is_none_or(|owner| owner == family_id))
            .cloned()
    }

    fn not_found(id: RecurringPaymentId) -> DomainError {
        RecurringError::RecurringPaymentNotFound {
            recurring_payment_id: id,
        }
        .into()
    }

    fn internal(message: &str) -> DomainError {
        DomainError::Internal {
            message: message.to_owned(),
        }
    }
}

impl RecurringPaymentRepository for InMemoryWorld {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
    ) -> Result<Option<RecurringPayment>, DomainError> {
        Ok(self
            .items
            .lock()
            .await
            .iter()
            .find(|i| i.family_id() == family_id && i.id() == id)
            .cloned())
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        filter: RecurringListFilter,
    ) -> Result<Vec<RecurringPayment>, DomainError> {
        let mut rows: Vec<RecurringPayment> = self
            .items
            .lock()
            .await
            .iter()
            .filter(|i| {
                i.family_id() == family_id
                    && !i.is_deleted()
                    && (filter.include_inactive || i.is_active())
                    && filter
                        .linked_loan_id
                        .is_none_or(|loan| i.linked_loan_id() == Some(loan))
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            let key = |i: &RecurringPayment| (i.next_due_date().is_none(), i.next_due_date());
            key(a)
                .cmp(&key(b))
                .then_with(|| a.name().as_ref().cmp(b.name().as_ref()))
                .then_with(|| a.id().into_inner().cmp(&b.id().into_inner()))
        });
        Ok(rows)
    }

    async fn insert_new(&self, item: &RecurringPayment) -> Result<(), DomainError> {
        self.items.lock().await.push(item.clone());
        Ok(())
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut RecurringPayment) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        let mut items = self.items.lock().await;
        let stored = items
            .iter_mut()
            .find(|i| i.family_id() == family_id && i.id() == id)
            .ok_or_else(|| Self::not_found(id))?;
        let mut working = stored.clone();
        let (value, events) = op(&mut working)?;
        *stored = working;
        Ok(Updated { value, events })
    }

    async fn record_payment<F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        idempotency_key: Uuid,
        expected: &RecordIdempotencyPayload,
        op: F,
    ) -> Result<(RecordPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut RecurringPayment,
                &domain::ledger::AccountAccess,
                &Category,
            ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let mut records = self.records.lock().await;
        if let Some(stored) = records
            .iter()
            .find(|r| r.family_id() == family_id && r.idempotency_key() == idempotency_key)
        {
            stored.verify_idempotent_replay(expected)?;
            return Ok((RecordPaymentOutcome::Replayed(stored.clone()), Vec::new()));
        }
        let mut items = self.items.lock().await;
        let stored = items
            .iter_mut()
            .find(|i| i.family_id() == family_id && i.id() == id)
            .ok_or_else(|| Self::not_found(id))?;
        let account = self
            .find_account(family_id, stored.payment_account_id())
            .await
            .ok_or_else(|| Self::internal("item account missing"))?;
        let category = self
            .find_category(family_id, stored.category_id())
            .await
            .ok_or_else(|| Self::internal("item category missing"))?;
        let mut working = stored.clone();
        let (record, events) = op(&mut working, &account, &category)?;
        *stored = working;
        records.push(record.clone());
        Ok((RecordPaymentOutcome::Created(record), events))
    }

    async fn reverse_record<F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        record_id: RecurringPaymentRecordId,
        op: F,
    ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut RecurringPayment,
                &mut RecurringPaymentRecord,
                Option<RecurringPaymentRecordId>,
                &domain::ledger::AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        let mut records = self.records.lock().await;
        let mut items = self.items.lock().await;
        let stored_item = items
            .iter_mut()
            .find(|i| i.family_id() == family_id && i.id() == id)
            .ok_or_else(|| Self::not_found(id))?;
        let latest = records
            .iter()
            .filter(|r| {
                r.family_id() == family_id && r.recurring_payment_id() == id && !r.is_reversed()
            })
            .map(RecurringPaymentRecord::id)
            .max_by_key(|rid| rid.into_inner());
        let stored_record = records
            .iter_mut()
            .find(|r| {
                r.family_id() == family_id && r.recurring_payment_id() == id && r.id() == record_id
            })
            .ok_or_else(|| Self::not_found(id))?;
        let account = self
            .find_account(family_id, stored_record.payment_account_id())
            .await
            .ok_or_else(|| Self::internal("record account missing"))?;
        let mut item = stored_item.clone();
        let mut record = stored_record.clone();
        let events = op(&mut item, &mut record, latest, &account)?;
        *stored_item = item;
        *stored_record = record.clone();
        Ok((record, events))
    }

    async fn list_records_keyset(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        filter: RecordListFilter,
    ) -> Result<Vec<RecurringPaymentRecord>, DomainError> {
        let mut rows: Vec<RecurringPaymentRecord> = self
            .records
            .lock()
            .await
            .iter()
            .filter(|r| {
                r.family_id() == family_id
                    && r.recurring_payment_id() == id
                    && filter
                        .cursor
                        .is_none_or(|cursor| r.id().into_inner() < cursor.into_inner())
            })
            .cloned()
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.id().into_inner()));
        rows.truncate(filter.fetch_limit as usize);
        Ok(rows)
    }

    async fn link_record_transaction(
        &self,
        family_id: FamilyId,
        record_id: RecurringPaymentRecordId,
        transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        let mut records = self.records.lock().await;
        if let Some(record) = records
            .iter_mut()
            .find(|r| r.family_id() == family_id && r.id() == record_id)
            && record.linked_transaction_id().is_none()
        {
            *record = rebuild(
                record,
                Some(transaction_id),
                record.reversal_transaction_id(),
            );
        }
        Ok(())
    }

    async fn link_record_reversal_transaction(
        &self,
        family_id: FamilyId,
        record_id: RecurringPaymentRecordId,
        reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        let mut records = self.records.lock().await;
        if let Some(record) = records
            .iter_mut()
            .find(|r| r.family_id() == family_id && r.id() == record_id)
            && record.reversal_transaction_id().is_none()
        {
            *record = rebuild(
                record,
                record.linked_transaction_id(),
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
    ) -> Result<RecordSweepClaim, DomainError> {
        Ok(RecordSweepClaim::default())
    }
}

fn rebuild(
    record: &RecurringPaymentRecord,
    linked_transaction_id: Option<TransactionId>,
    reversal_transaction_id: Option<TransactionId>,
) -> RecurringPaymentRecord {
    RecurringPaymentRecord::reconstitute(RecurringPaymentRecordParams {
        id: record.id(),
        recurring_payment_id: record.recurring_payment_id(),
        family_id: record.family_id(),
        actual_amount: record.actual_amount().clone(),
        paid_date: record.paid_date(),
        payment_account_id: record.payment_account_id(),
        category_id: record.category_id(),
        recorded_by: record.recorded_by(),
        prev_next_due_date: record.prev_next_due_date(),
        linked_transaction_id,
        idempotency_key: record.idempotency_key(),
        created_at: record.created_at(),
        reversed_at: record.reversed_at(),
        reversed_by: record.reversed_by(),
        reversal_transaction_id,
        ledger_attempts: 0,
        ledger_failed_at: record.ledger_failed_at(),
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

impl CategoryRepository for InMemoryWorld {
    async fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
    ) -> Result<Option<Category>, DomainError> {
        Ok(self.find_category(family_id, category_id).await)
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        kind: Option<CategoryKind>,
        include_deleted: bool,
    ) -> Result<Vec<Category>, DomainError> {
        Ok(self
            .categories
            .lock()
            .await
            .iter()
            .filter(|c| {
                c.family_id().is_none_or(|owner| owner == family_id)
                    && kind.is_none_or(|k| c.kind() == k)
                    && (include_deleted || !c.is_deleted())
            })
            .cloned()
            .collect())
    }

    async fn insert_new(&self, category: &Category) -> Result<(), DomainError> {
        self.categories.lock().await.push(category.clone());
        Ok(())
    }

    async fn update<T, F>(
        &self,
        _family_id: FamilyId,
        _category_id: CategoryId,
        _op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut Category) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        Err(Self::internal(
            "category updates are not used by recurring_service",
        ))
    }
}

impl LoanLinkReader for InMemoryWorld {
    async fn linked_loan(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> Result<Option<LinkedLoanView>, DomainError> {
        Ok(self
            .loans
            .lock()
            .await
            .iter()
            .find(|l| l.loan_id == loan_id && l.family_id == family_id)
            .cloned())
    }
}

// ─── Membership ────────────────────────────────────────────────────────────────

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

// ─── App & requests ────────────────────────────────────────────────────────────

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

/// `POST /recurring/{id}/records` with `"idempotency_key": key` added to `body`.
pub fn record_req(
    item_id: RecurringPaymentId,
    user_id: UserId,
    family: &str,
    key: Uuid,
    body: &Value,
) -> Result<Request<Body>> {
    let mut body = body.clone();
    body["idempotency_key"] = json!(key);
    request(
        Method::POST,
        &format!("/recurring/{item_id}/records"),
        user_id,
        family,
        Some(&body),
    )
}

pub fn reverse_req(
    item_id: RecurringPaymentId,
    record_id: &str,
    user_id: UserId,
    family: &str,
) -> Result<Request<Body>> {
    request(
        Method::POST,
        &format!("/recurring/{item_id}/records/{record_id}/reverse"),
        user_id,
        family,
        None,
    )
}

/// A record body without `idempotency_key` (see [`record_req`]).
pub fn record_body(amount: &str, paid_date: &str) -> Value {
    json!({
        "actual_amount": { "amount": amount, "currency": "MDL" },
        "paid_date": paid_date,
    })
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

/// Sends `req` and checks the RFC 9457 problem `expected_status` / `expected_code`.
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

pub fn assert_security_headers(headers: &HeaderMap) -> Result<()> {
    let nosniff = headers
        .get(header::X_CONTENT_TYPE_OPTIONS)
        .and_then(|v| v.to_str().ok());
    let cache = headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok());
    anyhow::ensure!(nosniff == Some("nosniff"), "missing nosniff: {nosniff:?}");
    anyhow::ensure!(cache == Some("no-store"), "missing no-store: {cache:?}");
    Ok(())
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
