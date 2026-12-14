//! Shared Layer 2b HTTP test harness and in-memory fakes for `ledger_service`.
#![allow(dead_code)]

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use chrono::NaiveDate;
use lambda_http::{
    aws_lambda_events::apigw::{
        ApiGatewayRequestAuthorizer, ApiGatewayRequestAuthorizerJwtDescription,
        ApiGatewayV2httpRequestContext,
    },
    request::RequestContext,
};
use rust_decimal::Decimal;
use serde_json::Value;
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    family::{MemberAccess, MembershipReader},
    fx::{ExchangeRate, ExchangeRateRepository},
    ledger::{
        AccountAccess, AmendOutcome, AmendedPair, Category, CategoryIcon, CategoryKind,
        CategoryName, CategoryParams, CategoryRepository, CreateCategoryParams, DatedRate,
        ExchangeRateReader, FamilyCurrencyReader, LedgerError, ListedTransaction,
        MutationTargetState, RecordOutcome, RecordTransactionContext, ReverseLoanPaymentOutcome,
        Transaction, TransactionIdempotencyPayload, TransactionKind, TransactionListFilter,
        TransactionRepository, derive_loan_payment_idempotency_key,
        derive_reversal_idempotency_key,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, GuestPermission, HexColor,
        LoanPaymentId, MemberId, Role, TransactionId, Updated, UserId,
    },
};
use infrastructure::events::SpyPublisher;
use ledger_service::{AppState, build_router};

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

/// Complete 7-actor RBAC matrix fixture for one family workspace.
#[derive(Debug, Clone)]
pub struct RoleMatrixFixture {
    pub family_id: FamilyId,
    pub other_family_id: FamilyId,
    pub owner: TestActor,
    pub member: TestActor,
    pub child: TestActor,
    pub guest_none: TestActor,
    pub guest_view: TestActor,
    pub guest_record_own: TestActor,
    pub guest_record_any: TestActor,
    pub removed_member: TestActor,
    pub outsider_user_id: UserId,
}

/// In-memory [`CategoryRepository`] fake for Layer 2b Axum handler tests.
#[derive(Default)]
pub struct InMemoryCategoryRepo {
    categories: Arc<Mutex<Vec<Category>>>,
    fail_all: Option<String>,
    fail_on_write: Option<String>,
}

/// In-memory [`TransactionRepository`] fake for Layer 2b Axum handler tests.
#[derive(Default)]
pub struct InMemoryTransactionRepo {
    accounts: Mutex<Vec<(FamilyId, AccountAccess)>>,
    categories: Arc<Mutex<Vec<Category>>>,
    transactions: Mutex<Vec<Transaction>>,
    fail_all: Option<String>,
    fail_on_write: Option<String>,
}

/// In-memory [`MembershipReader`] + [`FamilyCurrencyReader`] fake for Layer 2b tests.
#[derive(Default)]
pub struct InMemoryMembershipReader {
    members: Mutex<Vec<(FamilyId, TestActor)>>,
    home_currencies: Mutex<HashMap<FamilyId, CurrencyCode>>,
    home_currency_calls: AtomicUsize,
    fail_all: Option<String>,
}

/// In-memory [`ExchangeRateReader`] fake with call tracking for zero-N+1 & fast-path assertions.
#[derive(Default)]
pub struct FakeExchangeRateReader {
    rates: Mutex<HashMap<(CurrencyCode, CurrencyCode), Decimal>>,
    queried_pairs: Mutex<Vec<(CurrencyCode, CurrencyCode)>>,
    calls: AtomicUsize,
    fail_all: Option<String>,
    rows: Mutex<Vec<ExchangeRate>>,
    candidate_dates: Mutex<Vec<NaiveDate>>,
}

impl InMemoryCategoryRepo {
    pub fn with_categories(categories: Vec<Category>) -> Self {
        Self {
            categories: Arc::new(Mutex::new(categories)),
            fail_all: None,
            fail_on_write: None,
        }
    }

    pub fn failing_on_write(categories: Vec<Category>, message: impl Into<String>) -> Self {
        Self {
            categories: Arc::new(Mutex::new(categories)),
            fail_all: None,
            fail_on_write: Some(message.into()),
        }
    }

    pub fn shared_store(&self) -> Arc<Mutex<Vec<Category>>> {
        Arc::clone(&self.categories)
    }

    pub async fn stored_category(&self, category_id: CategoryId) -> Option<Category> {
        self.categories
            .lock()
            .await
            .iter()
            .find(|c| c.id() == category_id)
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

impl CategoryRepository for InMemoryCategoryRepo {
    async fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
    ) -> Result<Option<Category>, DomainError> {
        self.check_fail_all()?;
        Ok(self
            .categories
            .lock()
            .await
            .iter()
            .find(|c| is_visible_category(c, family_id) && c.id() == category_id)
            .cloned())
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        kind: Option<CategoryKind>,
        include_deleted: bool,
    ) -> Result<Vec<Category>, DomainError> {
        self.check_fail_all()?;
        Ok(self
            .categories
            .lock()
            .await
            .iter()
            .filter(|c| {
                is_visible_category(c, family_id)
                    && kind.is_none_or(|k| c.kind() == k)
                    && (include_deleted || !c.is_deleted())
            })
            .cloned()
            .collect())
    }

    async fn insert_new(&self, category: &Category) -> Result<(), DomainError> {
        self.check_fail_all()?;
        self.check_fail_write()?;
        let mut guard = self.categories.lock().await;
        if guard.iter().any(|c| c.id() == category.id()) {
            return Err(DomainError::Internal {
                message: "Duplicate category ID in InMemoryCategoryRepo".to_owned(),
            });
        }
        guard.push(category.clone());
        Ok(())
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut Category) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        self.check_fail_all()?;
        let mut guard = self.categories.lock().await;
        let idx = guard
            .iter()
            .position(|c| is_visible_category(c, family_id) && c.id() == category_id)
            .ok_or(DomainError::CategoryNotFound { category_id })?;
        let mut working = guard[idx].clone();
        let (value, events) = op(&mut working)?;
        self.check_fail_write()?;
        guard[idx] = working;
        Ok(Updated { value, events })
    }
}

impl InMemoryTransactionRepo {
    pub fn new(
        accounts: Vec<(FamilyId, AccountAccess)>,
        categories: Arc<Mutex<Vec<Category>>>,
    ) -> Self {
        Self {
            accounts: Mutex::new(accounts),
            categories,
            transactions: Mutex::new(Vec::new()),
            fail_all: None,
            fail_on_write: None,
        }
    }

    pub fn failing_on_write(
        accounts: Vec<(FamilyId, AccountAccess)>,
        categories: Arc<Mutex<Vec<Category>>>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            accounts: Mutex::new(accounts),
            categories,
            transactions: Mutex::new(Vec::new()),
            fail_all: None,
            fail_on_write: Some(message.into()),
        }
    }

    pub async fn seed_transactions(&self, txs: Vec<Transaction>) {
        self.transactions.lock().await.extend(txs);
    }

    pub async fn stored_count(&self) -> usize {
        self.transactions.lock().await.len()
    }

    pub async fn stored_transaction(&self, transaction_id: TransactionId) -> Option<Transaction> {
        self.transactions
            .lock()
            .await
            .iter()
            .find(|t| t.id() == transaction_id)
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

    async fn load_account(
        &self,
        family_id: FamilyId,
        account_id: Option<AccountId>,
    ) -> Result<Option<AccountAccess>, DomainError> {
        let Some(id) = account_id else {
            return Ok(None);
        };
        let found = self
            .accounts
            .lock()
            .await
            .iter()
            .find(|(fid, acc)| *fid == family_id && acc.account_id == id)
            .map(|(_, acc)| acc.clone());
        found
            .map(Some)
            .ok_or(DomainError::AccountNotFound { account_id: id })
    }

    async fn load_category(
        &self,
        family_id: FamilyId,
        category_id: Option<CategoryId>,
    ) -> Result<Option<Category>, DomainError> {
        let Some(id) = category_id else {
            return Ok(None);
        };
        let found = self
            .categories
            .lock()
            .await
            .iter()
            .find(|c| is_visible_category(c, family_id) && c.id() == id)
            .cloned();
        found
            .map(Some)
            .ok_or(DomainError::CategoryNotFound { category_id: id })
    }

    /// Mirrors the PG adapter: the original's source/destination accounts, soft-deleted
    /// ones included. Unknown ids are skipped, so the domain guard fails closed.
    async fn touched_accounts(&self, tx: &Transaction) -> Vec<AccountAccess> {
        let accounts = self.accounts.lock().await;
        [tx.source_account_id(), tx.destination_account_id()]
            .into_iter()
            .flatten()
            .filter_map(|id| {
                accounts
                    .iter()
                    .find(|(fid, acc)| *fid == tx.family_id() && acc.account_id == id)
                    .map(|(_, acc)| acc.clone())
            })
            .collect()
    }

    async fn mutation_target_state(
        &self,
        txs: &[Transaction],
        target: &Transaction,
    ) -> MutationTargetState {
        MutationTargetState {
            is_already_amended: has_active_amendment(txs, target),
            touched_accounts: self.touched_accounts(target).await,
        }
    }

    async fn owned_account_ids(
        &self,
        family_id: FamilyId,
        member_id: MemberId,
    ) -> HashSet<AccountId> {
        self.accounts
            .lock()
            .await
            .iter()
            .filter(|(fid, acc)| *fid == family_id && acc.owner_member_id == member_id)
            .map(|(_, acc)| acc.account_id)
            .collect()
    }
}

impl TransactionRepository for InMemoryTransactionRepo {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, DomainError> {
        self.check_fail_all()?;
        Ok(self
            .transactions
            .lock()
            .await
            .iter()
            .find(|t| t.family_id() == family_id && t.id() == transaction_id)
            .cloned())
    }

    async fn list_keyset(
        &self,
        family_id: FamilyId,
        filter: &TransactionListFilter,
    ) -> Result<Vec<ListedTransaction>, DomainError> {
        self.check_fail_all()?;
        let owned_accounts = match filter.scoped_to_member_id {
            Some(mid) => self.owned_account_ids(family_id, mid).await,
            None => HashSet::new(),
        };
        let txs = self.transactions.lock().await.clone();
        let superseded: HashSet<TransactionId> = txs
            .iter()
            .filter(|t| t.family_id() == family_id && !t.is_deleted())
            .filter_map(Transaction::amendment_of_id)
            .collect();
        let mut matched: Vec<Transaction> = txs
            .iter()
            .filter(|t| matches_list_filter(t, family_id, filter, &superseded, &owned_accounts))
            .cloned()
            .collect();
        matched.sort_by(|a, b| {
            b.occurred_at()
                .cmp(&a.occurred_at())
                .then_with(|| b.id().cmp(&a.id()))
        });
        let limit = filter.fetch_limit.clamp(1, 51) as usize;
        matched.truncate(limit);
        let mut listed = Vec::with_capacity(matched.len());
        for transaction in matched {
            let state = self.mutation_target_state(&txs, &transaction).await;
            listed.push(ListedTransaction { transaction, state });
        }
        Ok(listed)
    }

    async fn record<F>(
        &self,
        family_id: FamilyId,
        idempotency_key: Uuid,
        expected: &TransactionIdempotencyPayload,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        category_id: Option<CategoryId>,
        build: F,
    ) -> Result<(RecordOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        self.check_fail_all()?;
        if let Some(existing) = self
            .transactions
            .lock()
            .await
            .iter()
            .find(|t| t.family_id() == family_id && t.idempotency_key() == idempotency_key)
            .cloned()
        {
            existing.verify_idempotent_replay(expected)?;
            return Ok((RecordOutcome::Replayed(existing), Vec::new()));
        }

        let source_account = self.load_account(family_id, source_account_id).await?;
        let destination_account = self.load_account(family_id, destination_account_id).await?;
        let category = self.load_category(family_id, category_id).await?;
        let ctx = RecordTransactionContext {
            source_account,
            destination_account,
            category,
        };
        let (tx, events) = build(&ctx)?;
        self.check_fail_write()?;
        self.transactions.lock().await.push(tx.clone());
        Ok((RecordOutcome::Created(tx), events))
    }

    async fn amend<F>(
        &self,
        family_id: FamilyId,
        target_id: TransactionId,
        idempotency_key: Uuid,
        expected: &TransactionIdempotencyPayload,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        category_id: Option<CategoryId>,
        build: F,
    ) -> Result<(AmendOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &Transaction,
                &MutationTargetState,
                &RecordTransactionContext,
            ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        self.check_fail_all()?;
        let (original, is_already_amended) = {
            let guard = self.transactions.lock().await;
            if let Some(existing) = guard
                .iter()
                .find(|t| t.family_id() == family_id && t.idempotency_key() == idempotency_key)
                .cloned()
            {
                existing.verify_amendment_replay(target_id, expected)?;
                let rev_key = derive_reversal_idempotency_key(family_id, idempotency_key);
                let reversal = guard
                    .iter()
                    .find(|t| {
                        t.family_id() == family_id
                            && t.idempotency_key() == rev_key
                            && t.amendment_of_id() == Some(target_id)
                            && t.kind() == TransactionKind::Reversal
                    })
                    .cloned()
                    .ok_or_else(|| DomainError::Internal {
                        message: "Missing companion reversal row in InMemoryTransactionRepo"
                            .to_owned(),
                    })?;
                return Ok((
                    AmendOutcome::Replayed(AmendedPair {
                        reversal,
                        corrected: existing,
                    }),
                    Vec::new(),
                ));
            }
            let original = guard
                .iter()
                .find(|t| t.family_id() == family_id && t.id() == target_id)
                .cloned()
                .ok_or(DomainError::Ledger(LedgerError::TransactionNotFound {
                    transaction_id: target_id,
                }))?;
            let is_already_amended = has_active_amendment(&guard, &original);
            (original, is_already_amended)
        };
        let state = MutationTargetState {
            is_already_amended,
            touched_accounts: self.touched_accounts(&original).await,
        };

        let source_account = self.load_account(family_id, source_account_id).await?;
        let destination_account = self.load_account(family_id, destination_account_id).await?;
        let category = self.load_category(family_id, category_id).await?;
        let ctx = RecordTransactionContext {
            source_account,
            destination_account,
            category,
        };
        let (pair, events) = build(&original, &state, &ctx)?;
        self.check_fail_write()?;
        let mut guard = self.transactions.lock().await;
        guard.push(pair.reversal.clone());
        guard.push(pair.corrected.clone());
        Ok((AmendOutcome::Created(pair), events))
    }

    async fn soft_delete<F>(
        &self,
        family_id: FamilyId,
        target_id: TransactionId,
        op: F,
    ) -> Result<Vec<DomainEvent>, DomainError>
    where
        F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        self.check_fail_all()?;
        let mut guard = self.transactions.lock().await;
        let idx = guard
            .iter()
            .position(|t| t.family_id() == family_id && t.id() == target_id)
            .ok_or(DomainError::Ledger(LedgerError::TransactionNotFound {
                transaction_id: target_id,
            }))?;
        let mut working = guard[idx].clone();
        let state = self.mutation_target_state(&guard, &working).await;
        let events = op(&mut working, &state)?;
        self.check_fail_write()?;
        guard[idx] = working;
        Ok(events)
    }

    async fn reverse_loan_payment<F>(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        build: F,
    ) -> Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        self.check_fail_all()?;
        let reversal_key = derive_reversal_idempotency_key(family_id, payment_id.into_inner());
        let mut guard = self.transactions.lock().await;
        if let Some(existing) = guard
            .iter()
            .find(|t| t.family_id() == family_id && t.idempotency_key() == reversal_key)
            .cloned()
        {
            return Ok((ReverseLoanPaymentOutcome::Replayed(existing), Vec::new()));
        }
        let original_key = derive_loan_payment_idempotency_key(family_id, payment_id);
        let Some(original) = guard
            .iter()
            .find(|t| t.family_id() == family_id && t.idempotency_key() == original_key)
            .cloned()
        else {
            return Ok((ReverseLoanPaymentOutcome::OriginalNotLedgerized, Vec::new()));
        };
        let is_already_amended = has_active_amendment(&guard, &original);
        let (reversal, events) = build(&original, is_already_amended)?;
        self.check_fail_write()?;
        guard.push(reversal.clone());
        Ok((ReverseLoanPaymentOutcome::Created(reversal), events))
    }
}

impl InMemoryMembershipReader {
    pub fn from_fixture(fixture: &RoleMatrixFixture) -> Self {
        Self::from_fixture_with_currency(fixture, "USD")
    }

    pub fn from_fixture_with_currency(fixture: &RoleMatrixFixture, home_currency: &str) -> Self {
        let fid = fixture.family_id;
        let members = vec![
            (fid, fixture.owner.clone()),
            (fid, fixture.member.clone()),
            (fid, fixture.child.clone()),
            (fid, fixture.guest_none.clone()),
            (fid, fixture.guest_view.clone()),
            (fid, fixture.guest_record_own.clone()),
            (fid, fixture.guest_record_any.clone()),
            (fixture.other_family_id, fixture.owner.clone()),
        ];
        let mut home_currencies = HashMap::new();
        if let Ok(code) = CurrencyCode::try_new(home_currency) {
            home_currencies.insert(fid, code.clone());
            home_currencies.insert(fixture.other_family_id, code);
        }
        Self {
            members: Mutex::new(members),
            home_currencies: Mutex::new(home_currencies),
            home_currency_calls: AtomicUsize::new(0),
            fail_all: None,
        }
    }

    pub fn home_currency_call_count(&self) -> usize {
        self.home_currency_calls.load(Ordering::SeqCst)
    }

    pub async fn clear_home_currency(&self, family_id: FamilyId) {
        self.home_currencies.lock().await.remove(&family_id);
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

impl FamilyCurrencyReader for InMemoryMembershipReader {
    async fn find_home_currency(
        &self,
        family_id: FamilyId,
    ) -> Result<Option<CurrencyCode>, DomainError> {
        self.home_currency_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        Ok(self.home_currencies.lock().await.get(&family_id).cloned())
    }
}

impl FakeExchangeRateReader {
    pub fn with_rates(entries: &[(&str, &str, Decimal)]) -> Result<Self> {
        let mut map = HashMap::new();
        for &(base, quote, rate) in entries {
            let base_code = CurrencyCode::try_new(base)?;
            let quote_code = CurrencyCode::try_new(quote)?;
            map.insert((base_code, quote_code), rate);
        }
        Ok(Self {
            rates: Mutex::new(map),
            ..Self::default()
        })
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            fail_all: Some(message.into()),
            ..Self::default()
        }
    }

    pub fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub async fn queried_pairs(&self) -> Vec<(CurrencyCode, CurrencyCode)> {
        self.queried_pairs.lock().await.clone()
    }

    /// Stored official rows served by [`ExchangeRateRepository::find_candidates`] (`FX-07`).
    pub async fn set_rows(&self, rows: Vec<ExchangeRate>) {
        *self.rows.lock().await = rows;
    }

    /// `on_date` of every [`ExchangeRateRepository::find_candidates`] call, in order.
    pub async fn candidate_dates(&self) -> Vec<NaiveDate> {
        self.candidate_dates.lock().await.clone()
    }
}

impl ExchangeRateRepository for FakeExchangeRateReader {
    async fn store_all(&self, rates: &[ExchangeRate]) -> Result<u64, DomainError> {
        let mut rows = self.rows.lock().await;
        rows.extend_from_slice(rates);
        Ok(rates.len() as u64)
    }

    async fn find_candidates(
        &self,
        _base_currency: &CurrencyCode,
        _quote_currency: &CurrencyCode,
        on_date: NaiveDate,
    ) -> Result<Vec<ExchangeRate>, DomainError> {
        self.candidate_dates.lock().await.push(on_date);
        Ok(self.rows.lock().await.clone())
    }
}

impl ExchangeRateReader for FakeExchangeRateReader {
    async fn find_rate(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
        on_date: NaiveDate,
    ) -> Result<Option<DatedRate>, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.queried_pairs
            .lock()
            .await
            .push((base_currency.clone(), quote_currency.clone()));
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        Ok(self
            .rates
            .lock()
            .await
            .get(&(base_currency.clone(), quote_currency.clone()))
            .map(|&rate| DatedRate {
                rate,
                rate_date: on_date,
            }))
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
            guest_view: actor(Role::Guest, vec![GuestPermission::ViewAllTransactions]),
            guest_record_own: actor(Role::Guest, vec![GuestPermission::RecordOwnTransactions]),
            guest_record_any: actor(Role::Guest, vec![GuestPermission::RecordAnyTransaction]),
            removed_member: actor(Role::Member, vec![]),
            outsider_user_id: UserId::new_v4(),
        }
    }

    pub fn family_header(&self) -> String {
        self.family_id.to_string()
    }
}

pub fn test_app(
    category_repo: Arc<InMemoryCategoryRepo>,
    tx_repo: Arc<InMemoryTransactionRepo>,
    membership: Arc<InMemoryMembershipReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    test_app_with_rates(
        category_repo,
        tx_repo,
        membership,
        Arc::new(FakeExchangeRateReader::default()),
        spy,
    )
}

pub fn test_app_with_rates(
    category_repo: Arc<InMemoryCategoryRepo>,
    tx_repo: Arc<InMemoryTransactionRepo>,
    membership: Arc<InMemoryMembershipReader>,
    rate_reader: Arc<FakeExchangeRateReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    build_router(AppState::new(
        category_repo,
        tx_repo,
        membership,
        rate_reader,
        spy,
    ))
}

pub fn seed_system_category(name: &str, kind: CategoryKind) -> Result<Category> {
    Ok(Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id: None,
        name: CategoryName::try_new(name)?,
        kind,
        icon: Some(CategoryIcon::try_new("wallet")?),
        color: Some(HexColor::try_new("#112233")?),
        deleted_at: None,
    }))
}

pub fn seed_custom_category(
    family_id: FamilyId,
    owner: &TestActor,
    name: &str,
    kind: CategoryKind,
) -> Result<Category> {
    Ok(Category::create_custom(CreateCategoryParams {
        family_id,
        actor: FamilyActor::new(owner.member_id, owner.role, &owner.permissions),
        name: CategoryName::try_new(name)?,
        kind,
        icon: Some(CategoryIcon::try_new("tag")?),
        color: Some(HexColor::try_new("#445566")?),
    })?)
}

pub fn soft_delete_category_seed(category: &mut Category, owner: &TestActor) -> Result<()> {
    category.soft_delete(FamilyActor::new(
        owner.member_id,
        owner.role,
        &owner.permissions,
    ))?;
    Ok(())
}

pub fn seed_account_access(
    owner: &TestActor,
    kind: AccountKind,
    currency: &str,
    is_deleted: bool,
) -> Result<AccountAccess> {
    Ok(AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: owner.member_id,
        kind,
        currency: CurrencyCode::try_new(currency)?,
        is_deleted,
    })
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

fn matches_list_filter(
    tx: &Transaction,
    family_id: FamilyId,
    filter: &TransactionListFilter,
    superseded: &HashSet<TransactionId>,
    owned_accounts: &HashSet<AccountId>,
) -> bool {
    if tx.family_id() != family_id || tx.is_deleted() {
        return false;
    }
    if let Some((cursor_ts, cursor_id)) = filter.cursor
        && (tx.occurred_at(), tx.id()) >= (cursor_ts, cursor_id)
    {
        return false;
    }
    if filter
        .category_id
        .is_some_and(|cid| tx.category_id() != Some(cid))
    {
        return false;
    }
    if filter.account_id.is_some_and(|aid| {
        tx.source_account_id() != Some(aid) && tx.destination_account_id() != Some(aid)
    }) {
        return false;
    }
    if filter.kind.is_some_and(|k| tx.kind() != k) {
        return false;
    }
    if filter.from.is_some_and(|from| tx.occurred_at() < from) {
        return false;
    }
    if filter.to.is_some_and(|to| tx.occurred_at() > to) {
        return false;
    }
    if !filter.include_audit
        && (tx.kind() == TransactionKind::Reversal || superseded.contains(&tx.id()))
    {
        return false;
    }
    if let Some(mid) = filter.scoped_to_member_id {
        let touches_owned = tx
            .source_account_id()
            .is_some_and(|id| owned_accounts.contains(&id))
            || tx
                .destination_account_id()
                .is_some_and(|id| owned_accounts.contains(&id));
        if tx.recorded_by() != mid && !touches_owned {
            return false;
        }
    }
    true
}

/// Same predicate as the PG adapter's `EXISTS_ACTIVE_AMENDMENT_SQL`.
fn has_active_amendment(txs: &[Transaction], target: &Transaction) -> bool {
    txs.iter().any(|t| {
        t.family_id() == target.family_id()
            && t.amendment_of_id() == Some(target.id())
            && !t.is_deleted()
    })
}

fn is_visible_category(category: &Category, family_id: FamilyId) -> bool {
    category.family_id().is_none() || category.family_id() == Some(family_id)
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
