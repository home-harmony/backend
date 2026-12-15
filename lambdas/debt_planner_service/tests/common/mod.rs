//! Shared Layer 2b HTTP test harness and in-memory fakes for `debt_planner_service`.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use chrono::{DateTime, NaiveDate, Utc};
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

use debt_planner_service::{AppState, build_router};
use domain::{
    debt::{
        DebtError, LedgerSweepClaim, LinkedAccountBalanceReader, LinkedCard, Loan, LoanKind,
        LoanKindName, LoanKindParams, LoanKindRepository, LoanName, LoanPayment,
        LoanPaymentIdempotencyPayload, LoanPaymentListFilter, LoanPaymentParams, LoanRepository,
        LoanWithKind, NoBudgetSurplusReader, PendingLedgerizationPayment, RecordLoanPaymentOutcome,
        RepaymentPlan, RepaymentPlanRepository, Strategy, ZeroLinkedObligationsReader,
    },
    errors::DomainError,
    events::DomainEvent,
    family::{MemberAccess, MembershipReader},
    ledger::{AccountAccess, DatedRate, ExchangeRateReader, FamilyCurrencyReader},
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, GuestPermission, LoanId, LoanKindId,
        LoanPaymentId, MemberId, Role, SignedMoney, TransactionId, Updated, UserId,
    },
};
use infrastructure::events::SpyPublisher;
use uuid::Uuid;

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
    pub guest_view_loans: TestActor,
    pub guest_record_any: TestActor,
    pub guest_view_loans_record_own: TestActor,
    pub guest_view_loans_record_any: TestActor,
    pub guest_all: TestActor,
    pub removed_member: TestActor,
    pub outsider_user_id: UserId,
}

/// In-memory [`LoanKindRepository`] fake for Layer 2b Axum handler tests.
#[derive(Default)]
pub struct InMemoryLoanKindRepo {
    kinds: Mutex<Vec<LoanKind>>,
    fail_all: Option<String>,
}

/// In-memory [`LoanRepository`] fake backed by stored loans, payments, and payer accounts.
#[derive(Default)]
pub struct InMemoryLoanRepo {
    loans: Mutex<Vec<(Loan, LoanKindName)>>,
    payments: Mutex<Vec<LoanPayment>>,
    accounts: Mutex<Vec<(FamilyId, AccountAccess)>>,
    /// Ledger-derived card balances served by [`LinkedAccountBalanceReader`] (`LN-25`).
    card_balances: Mutex<Vec<(FamilyId, AccountId, SignedMoney)>>,
    /// Stored plans served by [`RepaymentPlanRepository`] (`LN-52`), in insertion order.
    plans: Mutex<Vec<RepaymentPlan>>,
    fail_all: Option<String>,
}

/// In-memory [`MembershipReader`] + [`FamilyCurrencyReader`] fake for Layer 2b Axum handler tests.
#[derive(Default)]
pub struct InMemoryMembershipReader {
    members: Mutex<Vec<(FamilyId, TestActor)>>,
    home_currencies: Mutex<BTreeMap<FamilyId, CurrencyCode>>,
    fail_all: Option<String>,
}

/// In-memory [`ExchangeRateReader`] fake for Layer 2b plan FX tests.
#[derive(Default)]
pub struct FakeExchangeRateReader {
    rates: Mutex<BTreeMap<(String, String), (Decimal, NaiveDate)>>,
    queried_dates: Mutex<Vec<NaiveDate>>,
}

impl InMemoryLoanKindRepo {
    pub fn with_kinds(kinds: Vec<LoanKind>) -> Self {
        Self {
            kinds: Mutex::new(kinds),
            fail_all: None,
        }
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            kinds: Mutex::new(Vec::new()),
            fail_all: Some(message.into()),
        }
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

impl LoanKindRepository for InMemoryLoanKindRepo {
    async fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
    ) -> Result<Option<LoanKind>, DomainError> {
        self.check_fail()?;
        Ok(self
            .kinds
            .lock()
            .await
            .iter()
            .find(|k| {
                k.id() == loan_kind_id
                    && (k.family_id() == Some(family_id) || k.family_id().is_none())
            })
            .cloned())
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> Result<Vec<LoanKind>, DomainError> {
        self.check_fail()?;
        let mut items: Vec<LoanKind> = self
            .kinds
            .lock()
            .await
            .iter()
            .filter(|k| {
                (k.family_id() == Some(family_id) || k.family_id().is_none())
                    && (include_deleted || !k.is_deleted())
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            b.is_system()
                .cmp(&a.is_system())
                .then(a.sort_order().cmp(&b.sort_order()))
                .then(a.name().as_str().cmp(b.name().as_str()))
        });
        Ok(items)
    }

    async fn insert_new(&self, loan_kind: &LoanKind) -> Result<(), DomainError> {
        self.check_fail()?;
        if loan_kind.is_system() {
            return Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
                loan_kind_id: loan_kind.id(),
            }));
        }
        self.kinds.lock().await.push(loan_kind.clone());
        Ok(())
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut LoanKind) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        self.check_fail()?;
        let mut guard = self.kinds.lock().await;
        let existing = guard
            .iter_mut()
            .find(|k| {
                k.id() == loan_kind_id
                    && (k.family_id() == Some(family_id) || k.family_id().is_none())
            })
            .ok_or(DomainError::Debt(DebtError::LoanKindNotFound {
                loan_kind_id,
            }))?;
        let mut cloned = existing.clone();
        let (value, events) = op(&mut cloned)?;
        if cloned.is_system() {
            return Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
                loan_kind_id,
            }));
        }
        *existing = cloned;
        Ok(Updated { value, events })
    }
}

impl InMemoryLoanRepo {
    pub fn with_loans(loans: Vec<(Loan, LoanKindName)>) -> Self {
        Self::with_loans_and_accounts(loans, Vec::new())
    }

    pub fn with_loans_and_accounts(
        loans: Vec<(Loan, LoanKindName)>,
        accounts: Vec<(FamilyId, AccountAccess)>,
    ) -> Self {
        Self {
            loans: Mutex::new(loans),
            payments: Mutex::new(Vec::new()),
            accounts: Mutex::new(accounts),
            card_balances: Mutex::new(Vec::new()),
            plans: Mutex::new(Vec::new()),
            fail_all: None,
        }
    }

    /// Number of stored plans across all families (`LN-52`).
    pub async fn plan_count(&self) -> usize {
        self.plans.lock().await.len()
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            fail_all: Some(message.into()),
            ..Self::with_loans(Vec::new())
        }
    }

    /// Sets the ledger-derived balance of a card account (negative = debt).
    pub async fn set_card_balance(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        balance: SignedMoney,
    ) {
        let mut guard = self.card_balances.lock().await;
        guard.retain(|(fid, id, _)| !(*fid == family_id && *id == account_id));
        guard.push((family_id, account_id, balance));
    }

    /// Marks an account soft-deleted; its ledger balance keeps being served (`LN-25` (d)).
    pub async fn soft_delete_account(&self, family_id: FamilyId, account_id: AccountId) {
        for (fid, acct) in self.accounts.lock().await.iter_mut() {
            if *fid == family_id && acct.account_id == account_id {
                acct.is_deleted = true;
            }
        }
    }

    async fn account(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<AccountAccess, DomainError> {
        self.accounts
            .lock()
            .await
            .iter()
            .find(|(fid, acct)| *fid == family_id && acct.account_id == account_id)
            .map(|(_, acct)| acct.clone())
            .ok_or(DomainError::AccountNotFound { account_id })
    }

    async fn card_balance(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        currency: &CurrencyCode,
    ) -> SignedMoney {
        self.card_balances
            .lock()
            .await
            .iter()
            .find(|(fid, id, _)| *fid == family_id && *id == account_id)
            .map(|(_, _, balance)| balance.clone())
            .unwrap_or_else(|| SignedMoney::zero(currency.clone()))
    }

    /// `LN-23`: another non-deleted loan already links `account_id`.
    fn ensure_not_linked_elsewhere(
        loans: &[(Loan, LoanKindName)],
        family_id: FamilyId,
        account_id: AccountId,
        loan_id: LoanId,
    ) -> Result<(), DomainError> {
        let taken = loans.iter().any(|(l, _)| {
            l.family_id() == family_id
                && l.id() != loan_id
                && !l.is_deleted()
                && l.linked_account_id() == Some(account_id)
        });
        if taken {
            return Err(DomainError::Debt(DebtError::AccountAlreadyLinked {
                account_id,
            }));
        }
        Ok(())
    }

    pub async fn loans_snapshot(&self) -> Vec<Loan> {
        self.loans
            .lock()
            .await
            .iter()
            .map(|(l, _)| l.clone())
            .collect()
    }

    pub async fn payments_snapshot(&self) -> Vec<LoanPayment> {
        self.payments.lock().await.clone()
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

impl LinkedAccountBalanceReader for InMemoryLoanRepo {
    async fn read_card_balances(
        &self,
        family_id: FamilyId,
        account_ids: &[AccountId],
    ) -> Result<Vec<(AccountId, SignedMoney)>, DomainError> {
        self.check_fail()?;
        let mut out = Vec::new();
        for &account_id in account_ids {
            let Ok(card) = self.account(family_id, account_id).await else {
                continue;
            };
            let balance = self
                .card_balance(family_id, account_id, &card.currency)
                .await;
            out.push((account_id, balance));
        }
        Ok(out)
    }
}

impl RepaymentPlanRepository for InMemoryLoanRepo {
    async fn insert_plan(&self, plan: &RepaymentPlan) -> Result<(), DomainError> {
        self.check_fail()?;
        self.plans.lock().await.push(plan.clone());
        Ok(())
    }

    async fn find_latest_plan(
        &self,
        family_id: FamilyId,
        strategy: Strategy,
    ) -> Result<Option<RepaymentPlan>, DomainError> {
        self.check_fail()?;
        Ok(self
            .plans
            .lock()
            .await
            .iter()
            .filter(|plan| plan.family_id() == family_id && plan.strategy() == strategy)
            .max_by_key(|plan| (plan.generated_at(), plan.id().into_inner()))
            .cloned())
    }
}

impl LoanRepository for InMemoryLoanRepo {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> Result<Option<LoanWithKind>, DomainError> {
        self.check_fail()?;
        Ok(self
            .loans
            .lock()
            .await
            .iter()
            .find(|(l, _)| l.family_id() == family_id && l.id() == loan_id)
            .map(|(loan, loan_kind_name)| LoanWithKind {
                loan: loan.clone(),
                loan_kind_name: loan_kind_name.clone(),
            }))
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> Result<Vec<LoanWithKind>, DomainError> {
        self.check_fail()?;
        let mut rows: Vec<LoanWithKind> = self
            .loans
            .lock()
            .await
            .iter()
            .filter(|(l, _)| l.family_id() == family_id && (include_deleted || !l.is_deleted()))
            .map(|(loan, loan_kind_name)| LoanWithKind {
                loan: loan.clone(),
                loan_kind_name: loan_kind_name.clone(),
            })
            .collect();
        rows.sort_by_key(|r| (r.loan.created_at(), r.loan.id()));
        Ok(rows)
    }

    async fn insert_new(&self, loan: &Loan) -> Result<(), DomainError> {
        self.check_fail()?;
        let fallback = LoanKindName::try_new("Mortgage")?;
        self.loans.lock().await.push((loan.clone(), fallback));
        Ok(())
    }

    async fn register_linked<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        op: F,
    ) -> Result<(Loan, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        self.check_fail()?;
        let card = self.account(family_id, account_id).await?;
        let (loan, events) = op(&card)?;
        let mut loans = self.loans.lock().await;
        Self::ensure_not_linked_elsewhere(&loans, family_id, account_id, loan.id())?;
        loans.push((loan.clone(), LoanKindName::try_new("Credit Card")?));
        Ok((loan, events))
    }

    async fn link_account<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        account_id: AccountId,
        op: F,
    ) -> Result<Updated<Loan>, DomainError>
    where
        F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
    {
        self.check_fail()?;
        let card = self.account(family_id, account_id).await?;
        let mut loans = self.loans.lock().await;
        let index = loans
            .iter()
            .position(|(l, _)| l.family_id() == family_id && l.id() == loan_id)
            .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
        let mut cloned = loans[index].0.clone();
        let events = op(&mut cloned, &card)?;
        Self::ensure_not_linked_elsewhere(&loans, family_id, account_id, loan_id)?;
        loans[index].0 = cloned.clone();
        Ok(Updated {
            value: cloned,
            events,
        })
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        self.check_fail()?;
        let mut guard = self.loans.lock().await;
        let (existing, _) = guard
            .iter_mut()
            .find(|(l, _)| l.family_id() == family_id && l.id() == loan_id)
            .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
        let mut cloned = existing.clone();
        let (value, events) = op(&mut cloned)?;
        *existing = cloned;
        Ok(Updated { value, events })
    }

    async fn record_payment<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        source_account_id: AccountId,
        idempotency_key: Uuid,
        expected: &LoanPaymentIdempotencyPayload,
        op: F,
    ) -> Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &AccountAccess,
                Option<&LinkedCard>,
                Option<NaiveDate>,
            ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        self.check_fail()?;
        let latest_paid_date = {
            let payments = self.payments.lock().await;
            if let Some(existing) = payments
                .iter()
                .find(|p| p.family_id() == family_id && p.idempotency_key() == idempotency_key)
            {
                existing.verify_idempotent_replay(expected)?;
                return Ok((
                    RecordLoanPaymentOutcome::Replayed(existing.clone()),
                    Vec::new(),
                ));
            }
            payments
                .iter()
                .filter(|p| p.family_id() == family_id && p.loan_id() == loan_id)
                .filter(|p| !p.is_reversed())
                .map(LoanPayment::paid_date)
                .max()
        };

        let mut loans = self.loans.lock().await;
        let (existing_loan, _) = loans
            .iter_mut()
            .find(|(l, _)| l.family_id() == family_id && l.id() == loan_id)
            .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
        let payer = self.account(family_id, source_account_id).await?;
        let linked_card = match existing_loan.linked_account_id() {
            Some(card_id) => {
                let access = self.account(family_id, card_id).await?;
                let balance = self
                    .card_balance(family_id, card_id, existing_loan.currency())
                    .await;
                Some(LinkedCard { access, balance })
            }
            None => None,
        };

        let mut cloned = existing_loan.clone();
        let (payment, events) = op(&mut cloned, &payer, linked_card.as_ref(), latest_paid_date)?;
        *existing_loan = cloned;
        self.payments.lock().await.push(payment.clone());
        Ok((RecordLoanPaymentOutcome::Created(payment), events))
    }

    async fn list_payments_keyset(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        filter: &LoanPaymentListFilter,
    ) -> Result<Vec<LoanPayment>, DomainError> {
        self.check_fail()?;
        let mut items: Vec<LoanPayment> = self
            .payments
            .lock()
            .await
            .iter()
            .filter(|p| {
                p.family_id() == family_id
                    && p.loan_id() == loan_id
                    && filter
                        .cursor
                        .is_none_or(|(dt, id)| (p.paid_date(), p.id()) < (dt, id))
            })
            .cloned()
            .collect();
        items.sort_by_key(|p| std::cmp::Reverse((p.paid_date(), p.id())));
        items.truncate(usize::try_from(filter.fetch_limit.clamp(1, 51)).unwrap_or(51));
        Ok(items)
    }

    async fn link_payment_transaction(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        self.check_fail()?;
        let mut payments = self.payments.lock().await;
        if let Some(slot) = payments
            .iter_mut()
            .find(|p| p.family_id() == family_id && p.id() == payment_id && !p.is_ledgerized())
        {
            *slot = with_ledger_links(slot, Some(transaction_id), slot.reversal_transaction_id());
        }
        Ok(())
    }

    /// In-memory claim: no `LN-51` bookkeeping (covered by the PostgreSQL tests).
    async fn claim_pending_ledgerization(
        &self,
        _now: DateTime<Utc>,
        created_before: DateTime<Utc>,
        limit: u32,
    ) -> Result<LedgerSweepClaim<PendingLedgerizationPayment>, DomainError> {
        self.check_fail()?;
        let loans = self.loans.lock().await;
        let payments = self.payments.lock().await;
        let mut out: Vec<PendingLedgerizationPayment> = payments
            .iter()
            .filter(|p| !p.is_ledgerized() && p.created_at() <= created_before)
            .filter_map(|p| {
                let loan_name = loans
                    .iter()
                    .find(|(l, _)| l.family_id() == p.family_id() && l.id() == p.loan_id())
                    .map(|(l, _)| l.name().clone())
                    .or_else(|| LoanName::try_new("Loan").ok())?;
                Some(PendingLedgerizationPayment {
                    payment: p.clone(),
                    loan_name,
                })
            })
            .collect();
        out.sort_by_key(|entry| (entry.payment.created_at(), entry.payment.id()));
        out.truncate(usize::try_from(limit.clamp(1, 500)).unwrap_or(500));
        Ok(LedgerSweepClaim {
            republish: out,
            newly_failed: Vec::new(),
        })
    }

    async fn reverse_payment<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        payment_id: LoanPaymentId,
        op: F,
    ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &mut LoanPayment,
                Option<LoanPaymentId>,
                &AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        self.check_fail()?;
        let mut loans = self.loans.lock().await;
        let (existing_loan, _) = loans
            .iter_mut()
            .find(|(l, _)| l.family_id() == family_id && l.id() == loan_id)
            .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
        let mut payments = self.payments.lock().await;
        let pay_idx = payments
            .iter()
            .position(|p| {
                p.family_id() == family_id && p.loan_id() == loan_id && p.id() == payment_id
            })
            .ok_or(DomainError::Debt(DebtError::LoanPaymentNotFound {
                payment_id,
            }))?;
        let latest_id = payments
            .iter()
            .filter(|p| p.family_id() == family_id && p.loan_id() == loan_id && !p.is_reversed())
            .max_by_key(|p| (p.created_at(), p.id()))
            .map(LoanPayment::id);
        let source_account_id = payments[pay_idx].source_account_id();
        let payer = self
            .accounts
            .lock()
            .await
            .iter()
            .find(|(fid, acct)| *fid == family_id && acct.account_id == source_account_id)
            .map(|(_, acct)| acct.clone())
            .ok_or(DomainError::AccountNotFound {
                account_id: source_account_id,
            })?;

        let mut cloned_loan = existing_loan.clone();
        let mut cloned_payment = payments[pay_idx].clone();
        let events = op(&mut cloned_loan, &mut cloned_payment, latest_id, &payer)?;
        *existing_loan = cloned_loan;
        payments[pay_idx] = cloned_payment.clone();
        Ok((cloned_payment, events))
    }

    async fn link_payment_reversal_transaction(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        self.check_fail()?;
        let mut payments = self.payments.lock().await;
        if let Some(slot) = payments.iter_mut().find(|p| {
            p.family_id() == family_id
                && p.id() == payment_id
                && p.reversal_transaction_id().is_none()
        }) {
            *slot = with_ledger_links(
                slot,
                slot.linked_transaction_id(),
                Some(reversal_transaction_id),
            );
        }
        Ok(())
    }

    async fn claim_pending_reversal_ledgerization(
        &self,
        _now: DateTime<Utc>,
        reversed_before: DateTime<Utc>,
        limit: u32,
    ) -> Result<LedgerSweepClaim<LoanPayment>, DomainError> {
        self.check_fail()?;
        let mut out: Vec<LoanPayment> = self
            .payments
            .lock()
            .await
            .iter()
            .filter(|p| {
                p.is_ledgerized()
                    && p.reversal_transaction_id().is_none()
                    && p.reversed_at().is_some_and(|ts| ts <= reversed_before)
            })
            .cloned()
            .collect();
        out.sort_by_key(|p| (p.reversed_at(), p.id()));
        out.truncate(usize::try_from(limit.clamp(1, 500)).unwrap_or(500));
        Ok(LedgerSweepClaim {
            republish: out,
            newly_failed: Vec::new(),
        })
    }
}

/// Copy of `payment` with new ledger links and the `LN-51` bookkeeping reset.
pub fn with_ledger_links(
    payment: &LoanPayment,
    linked_transaction_id: Option<TransactionId>,
    reversal_transaction_id: Option<TransactionId>,
) -> LoanPayment {
    LoanPayment::reconstitute(LoanPaymentParams {
        id: payment.id(),
        loan_id: payment.loan_id(),
        family_id: payment.family_id(),
        source_account_id: payment.source_account_id(),
        destination_account_id: payment.destination_account_id(),
        recorded_by: payment.recorded_by(),
        paid_date: payment.paid_date(),
        amount: payment.amount().clone(),
        source_amount: payment.source_amount().cloned(),
        principal_portion: payment.principal_portion().clone(),
        interest_portion: payment.interest_portion().clone(),
        remaining_balance: payment.remaining_balance().clone(),
        purpose: payment.purpose(),
        prev_next_payment_date: payment.prev_next_payment_date(),
        prev_payment_due_day: payment.prev_payment_due_day(),
        linked_transaction_id,
        idempotency_key: payment.idempotency_key(),
        created_at: payment.created_at(),
        reversed_at: payment.reversed_at(),
        reversed_by: payment.reversed_by(),
        reversal_transaction_id,
        ledger_attempts: 0,
        ledger_failed_at: None,
    })
}

impl InMemoryMembershipReader {
    pub fn from_fixture(fx: &RoleMatrixFixture) -> Self {
        let members = vec![
            (fx.family_id, fx.owner.clone()),
            (fx.family_id, fx.member.clone()),
            (fx.family_id, fx.child.clone()),
            (fx.family_id, fx.guest_none.clone()),
            (fx.family_id, fx.guest_view_loans.clone()),
            (fx.family_id, fx.guest_record_any.clone()),
            (fx.family_id, fx.guest_view_loans_record_own.clone()),
            (fx.family_id, fx.guest_view_loans_record_any.clone()),
            (fx.family_id, fx.guest_all.clone()),
        ];
        Self {
            members: Mutex::new(members),
            home_currencies: Mutex::new(BTreeMap::new()),
            fail_all: None,
        }
    }

    pub fn with_home_currency(fx: &RoleMatrixFixture, code: &str) -> Result<Self> {
        let reader = Self::from_fixture(fx);
        let currency = CurrencyCode::try_new(code)?;
        let mut map = BTreeMap::new();
        map.insert(fx.family_id, currency);
        Ok(Self {
            members: reader.members,
            home_currencies: Mutex::new(map),
            fail_all: None,
        })
    }
}

/// Official date given to rates added without one (before any test's "today").
pub fn default_rate_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap_or(NaiveDate::MIN)
}

impl FakeExchangeRateReader {
    pub fn with_rates(entries: Vec<(&str, &str, Decimal)>) -> Self {
        let mut map = BTreeMap::new();
        for (base, quote, rate) in entries {
            map.insert(
                (base.to_owned(), quote.to_owned()),
                (rate, default_rate_date()),
            );
        }
        Self {
            rates: Mutex::new(map),
            queried_dates: Mutex::new(Vec::new()),
        }
    }

    pub async fn set_rate(&self, base: &str, quote: &str, rate: Decimal) {
        self.set_dated_rate(base, quote, rate, default_rate_date())
            .await;
    }

    pub async fn set_dated_rate(&self, base: &str, quote: &str, rate: Decimal, date: NaiveDate) {
        self.rates
            .lock()
            .await
            .insert((base.to_owned(), quote.to_owned()), (rate, date));
    }

    /// `on_date` of every lookup, in call order.
    pub async fn queried_dates(&self) -> Vec<NaiveDate> {
        self.queried_dates.lock().await.clone()
    }
}

impl ExchangeRateReader for FakeExchangeRateReader {
    async fn find_rate(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
        on_date: NaiveDate,
    ) -> Result<Option<DatedRate>, DomainError> {
        self.queried_dates.lock().await.push(on_date);
        Ok(self
            .rates
            .lock()
            .await
            .get(&(
                base_currency.as_str().to_owned(),
                quote_currency.as_str().to_owned(),
            ))
            .filter(|(_, rate_date)| *rate_date <= on_date)
            .map(|&(rate, rate_date)| DatedRate { rate, rate_date }))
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
        if let Some(message) = &self.fail_all {
            return Err(DomainError::Internal {
                message: message.clone(),
            });
        }
        let guard = self.home_currencies.lock().await;
        if let Some(currency) = guard.get(&family_id) {
            return Ok(Some(currency.clone()));
        }
        Ok(Some(CurrencyCode::try_new("EUR")?))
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
            guest_view_loans: actor(Role::Guest, vec![GuestPermission::ViewLoans]),
            guest_record_any: actor(Role::Guest, vec![GuestPermission::RecordAnyTransaction]),
            guest_view_loans_record_own: actor(
                Role::Guest,
                vec![
                    GuestPermission::ViewLoans,
                    GuestPermission::RecordOwnTransactions,
                ],
            ),
            guest_view_loans_record_any: actor(
                Role::Guest,
                vec![
                    GuestPermission::ViewLoans,
                    GuestPermission::RecordAnyTransaction,
                ],
            ),
            guest_all: actor(Role::Guest, GuestPermission::all().to_vec()),
            removed_member: actor(Role::Member, vec![]),
            outsider_user_id: UserId::new_v4(),
        }
    }

    pub fn family_header(&self) -> String {
        self.family_id.to_string()
    }
}

pub fn test_app(
    kind_repo: Arc<InMemoryLoanKindRepo>,
    membership: Arc<InMemoryMembershipReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    test_app_with_loans(
        kind_repo,
        Arc::new(InMemoryLoanRepo::default()),
        membership,
        spy,
    )
}

pub fn test_app_with_loans(
    kind_repo: Arc<InMemoryLoanKindRepo>,
    loan_repo: Arc<InMemoryLoanRepo>,
    membership: Arc<InMemoryMembershipReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    test_app_with_rates(
        kind_repo,
        loan_repo,
        membership,
        Arc::new(FakeExchangeRateReader::default()),
        spy,
    )
}

pub fn test_app_with_rates(
    kind_repo: Arc<InMemoryLoanKindRepo>,
    loan_repo: Arc<InMemoryLoanRepo>,
    membership: Arc<InMemoryMembershipReader>,
    rate_reader: Arc<FakeExchangeRateReader>,
    spy: Arc<SpyPublisher>,
) -> Router {
    build_router(AppState::new(
        kind_repo,
        loan_repo,
        membership,
        rate_reader,
        Arc::new(ZeroLinkedObligationsReader),
        Arc::new(NoBudgetSurplusReader),
        spy,
    ))
}

pub fn seed_system_kind(code: &str, name: &str, sort_order: i16) -> Result<LoanKind> {
    Ok(LoanKind::reconstitute(LoanKindParams {
        id: LoanKindId::new_v4(),
        family_id: None,
        code: code.to_owned(),
        name: LoanKindName::try_new(name)?,
        is_system: true,
        sort_order,
        deleted_at: None,
    }))
}

pub fn seed_custom_kind(family_id: FamilyId, name: &str) -> Result<LoanKind> {
    let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
    let (kind, _) = LoanKind::create_custom(family_id, owner, LoanKindName::try_new(name)?)?;
    Ok(kind)
}

pub fn get_req(uri: &str, user_id: UserId, family_header: &str) -> Result<Request<Body>> {
    request_with_auth(Method::GET, uri, Some(user_id), Some(family_header), None)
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
    // 600-month plans (`LN-38` horizon) serialize to a few hundred KiB.
    let body = to_bytes(resp.into_body(), 8 * 1024 * 1024).await?.to_vec();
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
    anyhow::ensure!(nosniff == Some("nosniff"), "missing nosniff: {nosniff:?}");
    anyhow::ensure!(cache == Some("no-store"), "missing no-store: {cache:?}");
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
