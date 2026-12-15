//! Layer 2b Axum `oneshot()` tests for `budget_service` (`specs/api/budget-approval.md`,
//! Sprint 6 B3: `BG-01..06`, `BG-08`, `BG-16..35`, `BG-37..38`).

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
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
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

use budget_service::{AppState, build_router};
use domain::{
    budget::{
        BudgetEnvelope, BudgetEnvelopeParams, BudgetError, BudgetEvent, BudgetRepository,
        BudgetStatus, CreateDraftOutcome, EnvelopeKind, MonthlyBudget, MonthlyBudgetParams,
    },
    errors::DomainError,
    events::DomainEvent,
    family::{MemberAccess, MembershipReader},
    ledger::{
        Category, CategoryKind, CategoryName, CategoryParams, CategoryRepository, DatedRate,
        ExchangeRateReader, FamilyCurrencyReader,
    },
    recurring::{
        PaymentFrequency, RawDueDay, RawFrequencyConfig, RecordIdempotencyPayload,
        RecordListFilter, RecordPaymentOutcome, RecordSweepClaim, RecurringKind,
        RecurringListFilter, RecurringName, RecurringPayment, RecurringPaymentParams,
        RecurringPaymentRecord, RecurringPaymentRepository, Schedule,
    },
    shared_kernel::{
        AccountId, BudgetEnvelopeId, BudgetId, CategoryId, CurrencyCode, FamilyId, GuestPermission,
        LoanId, MemberId, NonNegativeMoney, PositiveMoney, RecurringPaymentId,
        RecurringPaymentRecordId, Role, TransactionId, Updated, UserId, YearMonth,
    },
};
use infrastructure::events::SpyPublisher;

// ─── In-memory test world ─────────────────────────────────────────────────────

#[derive(Default)]
struct InMemoryBudgetWorld {
    budgets: Mutex<HashMap<(FamilyId, YearMonth), MonthlyBudget>>,
    recurring: Mutex<Vec<RecurringPayment>>,
    categories: Mutex<Vec<Category>>,
    rates: Mutex<Vec<(CurrencyCode, CurrencyCode, NaiveDate, Decimal)>>,
    members: Mutex<HashMap<(FamilyId, UserId), MemberAccess>>,
    currencies: Mutex<HashMap<FamilyId, CurrencyCode>>,
}

impl BudgetRepository for InMemoryBudgetWorld {
    async fn find_by_month(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
    ) -> Result<Option<MonthlyBudget>, DomainError> {
        Ok(self
            .budgets
            .lock()
            .await
            .get(&(family_id, year_month))
            .cloned())
    }

    async fn create_if_absent(
        &self,
        budget: &MonthlyBudget,
    ) -> Result<CreateDraftOutcome, DomainError> {
        let mut map = self.budgets.lock().await;
        let key = (budget.family_id(), budget.year_month());
        if let Some(existing) = map.get(&key) {
            return Ok(CreateDraftOutcome::Existing(existing.clone()));
        }
        map.insert(key, budget.clone());
        Ok(CreateDraftOutcome::Created(budget.clone()))
    }

    async fn update_budget<F>(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
        op: F,
    ) -> Result<Updated<MonthlyBudget>, DomainError>
    where
        F: Fn(&mut MonthlyBudget) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
    {
        let mut map = self.budgets.lock().await;
        let key = (family_id, year_month);
        let mut budget = map
            .get(&key)
            .cloned()
            .ok_or(BudgetError::BudgetNotFound { year_month })?;
        let events = op(&mut budget)?;
        map.insert(key, budget.clone());
        Ok(Updated {
            value: budget,
            events,
        })
    }
}

impl RecurringPaymentRepository for InMemoryBudgetWorld {
    async fn find_by_id(
        &self,
        _family_id: FamilyId,
        _id: RecurringPaymentId,
    ) -> Result<Option<RecurringPayment>, DomainError> {
        Ok(None)
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        filter: RecurringListFilter,
    ) -> Result<Vec<RecurringPayment>, DomainError> {
        Ok(self
            .recurring
            .lock()
            .await
            .iter()
            .filter(|item| {
                item.family_id() == family_id
                    && !item.is_deleted()
                    && (filter.include_inactive || item.is_active())
                    && filter
                        .linked_loan_id
                        .is_none_or(|lid| item.linked_loan_id() == Some(lid))
            })
            .cloned()
            .collect())
    }

    async fn insert_new(&self, _item: &RecurringPayment) -> Result<(), DomainError> {
        Ok(())
    }

    async fn update<T, F>(
        &self,
        _family_id: FamilyId,
        _id: RecurringPaymentId,
        _op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut RecurringPayment) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        unreachable!("not used by budget_service")
    }

    async fn record_payment<F>(
        &self,
        _family_id: FamilyId,
        _id: RecurringPaymentId,
        _idempotency_key: Uuid,
        _expected: &RecordIdempotencyPayload,
        _op: F,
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
        unreachable!("not used by budget_service")
    }

    async fn reverse_record<F>(
        &self,
        _family_id: FamilyId,
        _id: RecurringPaymentId,
        _record_id: RecurringPaymentRecordId,
        _op: F,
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
        unreachable!("not used by budget_service")
    }

    async fn list_records_keyset(
        &self,
        _family_id: FamilyId,
        _id: RecurringPaymentId,
        _filter: RecordListFilter,
    ) -> Result<Vec<RecurringPaymentRecord>, DomainError> {
        Ok(Vec::new())
    }

    async fn link_record_transaction(
        &self,
        _family_id: FamilyId,
        _record_id: RecurringPaymentRecordId,
        _transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    async fn link_record_reversal_transaction(
        &self,
        _family_id: FamilyId,
        _record_id: RecurringPaymentRecordId,
        _reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    async fn claim_pending_ledgerization(
        &self,
        _now: DateTime<Utc>,
        _created_before: DateTime<Utc>,
        _limit: u32,
    ) -> Result<RecordSweepClaim, DomainError> {
        unreachable!("not used by budget_service")
    }
}

impl CategoryRepository for InMemoryBudgetWorld {
    async fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
    ) -> Result<Option<Category>, DomainError> {
        Ok(self
            .categories
            .lock()
            .await
            .iter()
            .find(|c| c.id() == category_id && c.family_id().is_none_or(|f| f == family_id))
            .cloned())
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
                c.family_id().is_none_or(|f| f == family_id)
                    && kind.is_none_or(|k| c.kind() == k)
                    && (include_deleted || !c.is_deleted())
            })
            .cloned()
            .collect())
    }

    async fn insert_new(&self, _category: &Category) -> Result<(), DomainError> {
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
        unreachable!("not used by budget_service")
    }
}

impl ExchangeRateReader for InMemoryBudgetWorld {
    async fn find_rate(
        &self,
        base: &CurrencyCode,
        quote: &CurrencyCode,
        on_date: NaiveDate,
    ) -> Result<Option<DatedRate>, DomainError> {
        let rates = self.rates.lock().await;
        let best = rates
            .iter()
            .filter(|(b, q, d, _)| b == base && q == quote && *d <= on_date)
            .max_by_key(|(_, _, d, _)| *d)
            .map(|(_, _, rate_date, rate)| DatedRate {
                rate: *rate,
                rate_date: *rate_date,
            });
        Ok(best)
    }
}

impl MembershipReader for InMemoryBudgetWorld {
    async fn find_active_membership(
        &self,
        family_id: FamilyId,
        user_id: UserId,
    ) -> Result<Option<MemberAccess>, DomainError> {
        Ok(self
            .members
            .lock()
            .await
            .get(&(family_id, user_id))
            .cloned())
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
            .any(|((fid, _), m)| *fid == family_id && m.member_id == member_id))
    }
}

impl FamilyCurrencyReader for InMemoryBudgetWorld {
    async fn find_home_currency(
        &self,
        family_id: FamilyId,
    ) -> Result<Option<CurrencyCode>, DomainError> {
        Ok(self.currencies.lock().await.get(&family_id).cloned())
    }
}

// ─── Shared Fixture (`budget-approval.md`) ────────────────────────────────────

struct Fixture {
    world: Arc<InMemoryBudgetWorld>,
    spy: Arc<SpyPublisher>,
    family_id: FamilyId,
    owner: (UserId, MemberId),
    member: UserId,
    child: UserId,
    guest_view: UserId,
    guest_none: UserId,
    guest_other_perms: UserId,
    guest_all_perms: UserId,
    cat_rent: CategoryId,
    cat_utilities: CategoryId,
    cat_insurance: CategoryId,
    cat_groceries: CategoryId,
    cat_dining: CategoryId,
    cat_transport: CategoryId,
    cat_salary: CategoryId,
    cat_x_food: CategoryId,
    cat_sys_healthcare: CategoryId,
    account_id: AccountId,
}

fn cur(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).unwrap_or_else(|e| panic!("currency {code}: {e}"))
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap_or(NaiveDate::MIN)
}

fn ts(y: i32, m: u32, day: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, day, h, min, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

fn make_category(
    family_id: Option<FamilyId>,
    name: &str,
    kind: CategoryKind,
    deleted: bool,
) -> Result<Category> {
    Ok(Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id,
        name: CategoryName::try_new(name)?,
        kind,
        icon: None,
        color: None,
        deleted_at: deleted.then_some(ts(2026, 6, 1, 0, 0)),
    }))
}

#[allow(clippy::too_many_arguments)]
fn make_recurring(
    family_id: FamilyId,
    name: &str,
    kind: RecurringKind,
    freq: PaymentFrequency,
    anchor: Option<i64>,
    amount: Decimal,
    currency: &str,
    category_id: CategoryId,
    account_id: AccountId,
    linked_loan_id: Option<LoanId>,
    is_active: bool,
    deleted: bool,
) -> Result<RecurringPayment> {
    let config = match freq {
        PaymentFrequency::Irregular => None,
        PaymentFrequency::Monthly => Some(RawFrequencyConfig {
            due_day: Some(RawDueDay::Number(1)),
            anchor_month: None,
        }),
        PaymentFrequency::Quarterly | PaymentFrequency::Annual => Some(RawFrequencyConfig {
            due_day: Some(RawDueDay::Number(1)),
            anchor_month: anchor,
        }),
    };
    Ok(RecurringPayment::reconstitute(RecurringPaymentParams {
        id: RecurringPaymentId::new_v4(),
        family_id,
        name: RecurringName::try_new(name)?,
        kind,
        amount: PositiveMoney::new(amount, cur(currency))?,
        is_variable_amount: false,
        schedule: Schedule::try_new(freq, config)?,
        payment_account_id: account_id,
        category_id,
        linked_loan_id,
        next_due_date: (freq != PaymentFrequency::Irregular).then_some(d(2027, 1, 1)),
        is_active,
        notes: None,
        created_at: ts(2026, 1, 1, 0, 0),
        deleted_at: deleted.then_some(ts(2026, 6, 1, 0, 0)),
    }))
}

impl Fixture {
    async fn new() -> Result<Self> {
        let world = Arc::new(InMemoryBudgetWorld::default());
        let family_id = FamilyId::new_v4();
        let other_family_id = FamilyId::new_v4();
        world.currencies.lock().await.insert(family_id, cur("MDL"));
        world
            .currencies
            .lock()
            .await
            .insert(other_family_id, cur("MDL"));

        let owner_user = UserId::new_v4();
        let owner_member = MemberId::new_v4();
        let member = UserId::new_v4();
        let child = UserId::new_v4();
        let guest_view = UserId::new_v4();
        let guest_none = UserId::new_v4();
        let guest_other_perms = UserId::new_v4();
        let guest_all_perms = UserId::new_v4();

        {
            let mut m = world.members.lock().await;
            m.insert(
                (family_id, owner_user),
                MemberAccess {
                    member_id: owner_member,
                    role: Role::Owner,
                    permissions: vec![],
                },
            );
            m.insert(
                (family_id, member),
                MemberAccess {
                    member_id: MemberId::new_v4(),
                    role: Role::Member,
                    permissions: vec![],
                },
            );
            m.insert(
                (family_id, child),
                MemberAccess {
                    member_id: MemberId::new_v4(),
                    role: Role::Child,
                    permissions: vec![],
                },
            );
            m.insert(
                (family_id, guest_view),
                MemberAccess {
                    member_id: MemberId::new_v4(),
                    role: Role::Guest,
                    permissions: vec![GuestPermission::ViewBudget],
                },
            );
            m.insert(
                (family_id, guest_none),
                MemberAccess {
                    member_id: MemberId::new_v4(),
                    role: Role::Guest,
                    permissions: vec![],
                },
            );
            m.insert(
                (family_id, guest_other_perms),
                MemberAccess {
                    member_id: MemberId::new_v4(),
                    role: Role::Guest,
                    permissions: vec![
                        GuestPermission::ViewLoans,
                        GuestPermission::ViewAllTransactions,
                    ],
                },
            );
            m.insert(
                (family_id, guest_all_perms),
                MemberAccess {
                    member_id: MemberId::new_v4(),
                    role: Role::Guest,
                    permissions: vec![
                        GuestPermission::RecordOwnTransactions,
                        GuestPermission::RecordAnyTransaction,
                        GuestPermission::ViewAllTransactions,
                        GuestPermission::ViewAllAccounts,
                        GuestPermission::ManageOwnAccounts,
                        GuestPermission::ViewLoans,
                        GuestPermission::ViewBudget,
                        GuestPermission::ViewReports,
                        GuestPermission::ViewRecurring,
                        GuestPermission::ViewGoals,
                    ],
                },
            );
        }

        let rent = make_category(Some(family_id), "Rent", CategoryKind::Expense, false)?;
        let utilities = make_category(Some(family_id), "Utilities", CategoryKind::Expense, false)?;
        let insurance = make_category(Some(family_id), "Insurance", CategoryKind::Expense, false)?;
        let sport = make_category(Some(family_id), "Sport", CategoryKind::Expense, false)?;
        let entertainment = make_category(
            Some(family_id),
            "Entertainment",
            CategoryKind::Expense,
            false,
        )?;
        let groceries = make_category(Some(family_id), "Groceries", CategoryKind::Expense, false)?;
        let dining = make_category(Some(family_id), "Dining", CategoryKind::Expense, false)?;
        let transport = make_category(Some(family_id), "Transport", CategoryKind::Expense, false)?;
        let salary = make_category(Some(family_id), "Salary", CategoryKind::Income, false)?;
        let x_food = make_category(
            Some(other_family_id),
            "X-Food",
            CategoryKind::Expense,
            false,
        )?;
        let healthcare = make_category(None, "Healthcare", CategoryKind::Expense, false)?;

        let (
            cat_rent,
            cat_utilities,
            cat_insurance,
            cat_sport,
            cat_entertainment,
            cat_groceries,
            cat_dining,
            cat_transport,
            cat_salary,
            cat_x_food,
            cat_sys_healthcare,
        ) = (
            rent.id(),
            utilities.id(),
            insurance.id(),
            sport.id(),
            entertainment.id(),
            groceries.id(),
            dining.id(),
            transport.id(),
            salary.id(),
            x_food.id(),
            healthcare.id(),
        );
        world.categories.lock().await.extend([
            rent,
            utilities,
            insurance,
            sport,
            entertainment,
            groceries,
            dining,
            transport,
            salary,
            x_food,
            healthcare,
        ]);

        // Exchange rates: bnm MDL/EUR 19.40 @2027-01-02, 19.50 @2027-01-10.
        world.rates.lock().await.extend([
            (cur("MDL"), cur("EUR"), d(2027, 1, 2), dec!(19.40)),
            (cur("MDL"), cur("EUR"), d(2027, 1, 10), dec!(19.50)),
        ]);

        let account_id = AccountId::new_v4();
        let loan_l1 = LoanId::new_v4();
        // Recurring payments R1..R7 + family X item.
        world.recurring.lock().await.extend([
            make_recurring(
                family_id,
                "Rent",
                RecurringKind::Rent,
                PaymentFrequency::Monthly,
                None,
                dec!(6000.00),
                "MDL",
                cat_rent,
                account_id,
                None,
                true,
                false,
            )?,
            make_recurring(
                family_id,
                "Internet",
                RecurringKind::Utility,
                PaymentFrequency::Monthly,
                None,
                dec!(250.00),
                "MDL",
                cat_utilities,
                account_id,
                None,
                true,
                false,
            )?,
            make_recurring(
                family_id,
                "Electricity",
                RecurringKind::Utility,
                PaymentFrequency::Quarterly,
                Some(1),
                dec!(900.00),
                "MDL",
                cat_utilities,
                account_id,
                None,
                true,
                false,
            )?,
            make_recurring(
                family_id,
                "Car insurance",
                RecurringKind::Insurance,
                PaymentFrequency::Annual,
                Some(3),
                dec!(120.00),
                "EUR",
                cat_insurance,
                account_id,
                Some(loan_l1),
                true,
                false,
            )?,
            make_recurring(
                family_id,
                "Gym",
                RecurringKind::Other,
                PaymentFrequency::Irregular,
                None,
                dec!(500.00),
                "MDL",
                cat_sport,
                account_id,
                None,
                true,
                false,
            )?,
            make_recurring(
                family_id,
                "Streaming",
                RecurringKind::Subscription,
                PaymentFrequency::Monthly,
                None,
                dec!(150.00),
                "MDL",
                cat_entertainment,
                account_id,
                None,
                false,
                false,
            )?,
            make_recurring(
                family_id,
                "Newspaper",
                RecurringKind::Subscription,
                PaymentFrequency::Monthly,
                None,
                dec!(80.00),
                "MDL",
                cat_entertainment,
                account_id,
                None,
                true,
                true,
            )?,
            make_recurring(
                other_family_id,
                "Other",
                RecurringKind::Other,
                PaymentFrequency::Monthly,
                None,
                dec!(999.00),
                "MDL",
                cat_x_food,
                AccountId::new_v4(),
                None,
                true,
                false,
            )?,
        ]);

        // Previous month 2026-12 active budget.
        let prev_budget = MonthlyBudget::reconstitute(MonthlyBudgetParams {
            id: BudgetId::new_v4(),
            family_id,
            year_month: YearMonth::from_ym(2026, 12)?,
            total_income_expected: NonNegativeMoney::new(dec!(25000.00), cur("MDL"))?,
            status: BudgetStatus::Active,
            envelopes: vec![
                BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
                    id: BudgetEnvelopeId::new_v4(),
                    category_id: cat_rent,
                    kind: EnvelopeKind::Committed,
                    limit_amount: NonNegativeMoney::new(dec!(5800.00), cur("MDL"))?,
                    order_index: 0,
                    alert_threshold_percent: 80,
                }),
                BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
                    id: BudgetEnvelopeId::new_v4(),
                    category_id: cat_groceries,
                    kind: EnvelopeKind::Discretionary,
                    limit_amount: NonNegativeMoney::new(dec!(3000.00), cur("MDL"))?,
                    order_index: 3,
                    alert_threshold_percent: 80,
                }),
                BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
                    id: BudgetEnvelopeId::new_v4(),
                    category_id: cat_dining,
                    kind: EnvelopeKind::Discretionary,
                    limit_amount: NonNegativeMoney::new(dec!(1000.00), cur("MDL"))?,
                    order_index: 4,
                    alert_threshold_percent: 90,
                }),
            ],
            created_at: ts(2026, 12, 1, 0, 0),
            created_by: owner_member,
            approved_at: Some(ts(2026, 12, 2, 10, 0)),
            approved_by: Some(owner_member),
        });
        world
            .budgets
            .lock()
            .await
            .insert((family_id, YearMonth::from_ym(2026, 12)?), prev_budget);

        Ok(Self {
            world,
            spy: Arc::new(SpyPublisher::new()),
            family_id,
            owner: (owner_user, owner_member),
            member,
            child,
            guest_view,
            guest_none,
            guest_other_perms,
            guest_all_perms,
            cat_rent,
            cat_utilities,
            cat_insurance,
            cat_groceries,
            cat_dining,
            cat_transport,
            cat_salary,
            cat_x_food,
            cat_sys_healthcare,
            account_id,
        })
    }

    fn app_at(&self, now: DateTime<Utc>) -> Router {
        build_router(AppState::with_clock(
            Arc::clone(&self.world),
            Arc::clone(&self.world),
            Arc::clone(&self.world),
            Arc::clone(&self.world),
            Arc::clone(&self.world),
            Arc::clone(&self.spy),
            Arc::new(move || now),
        ))
    }

    async fn send(
        &self,
        now: DateTime<Utc>,
        method: Method,
        uri: &str,
        user: UserId,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-family-id", self.family_id.to_string());
        let raw = match body {
            Some(v) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let mut req = builder.body(raw)?;
        let mut claims = HashMap::new();
        claims.insert("sub".to_owned(), user.to_string());
        claims.insert("token_use".to_owned(), "id".to_owned());
        claims.insert("email".to_owned(), "user@example.com".to_owned());
        claims.insert("email_verified".to_owned(), "true".to_owned());
        let mut ctx = ApiGatewayV2httpRequestContext::default();
        let mut auth = ApiGatewayRequestAuthorizer::default();
        let mut jwt = ApiGatewayRequestAuthorizerJwtDescription::default();
        jwt.claims = claims;
        auth.jwt = Some(jwt);
        ctx.authorizer = Some(auth);
        req.extensions_mut()
            .insert(RequestContext::ApiGatewayV2(ctx));

        let resp = self.app_at(now).oneshot(req).await?;
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await?;
        let json: Value = serde_json::from_slice(&bytes)?;
        Ok((status, json))
    }

    async fn create_draft_2027_01(&self) -> Result<Value> {
        let (status, body) = self
            .send(
                ts(2027, 1, 3, 9, 0),
                Method::POST,
                "/budget/2027/01",
                self.owner.0,
                None,
            )
            .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        Ok(body)
    }
}

fn envelope_names_and_limits(body: &Value) -> Vec<(String, String, String, i64, i64)> {
    body["envelopes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|e| {
            (
                e["category_id"].as_str().unwrap_or_default().to_owned(),
                e["kind"].as_str().unwrap_or_default().to_owned(),
                e["limit_amount"]["amount"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                e["order_index"].as_i64().unwrap_or(-1),
                e["alert_threshold_percent"].as_i64().unwrap_or(-1),
            )
        })
        .collect()
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn bg_01_bg_02_bg_06_create_draft_seeds_committed_copies_discretionary_and_emits_event()
-> Result<()> {
    let fx = Fixture::new().await?;
    let now = ts(2027, 1, 3, 9, 0);
    let (status, body) = fx
        .send(now, Method::POST, "/budget/2027/01", fx.owner.0, None)
        .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["year_month"], "2027-01");
    assert_eq!(body["status"], "draft");
    assert_eq!(body["approved_by"], Value::Null);
    assert_eq!(body["approved_at"], Value::Null);
    assert_eq!(
        body["total_income_expected"],
        json!({ "amount": "25000.00", "currency": "MDL" }),
        "{}",
        "BG-02"
    );

    assert_eq!(
        envelope_names_and_limits(&body),
        vec![
            (
                fx.cat_insurance.to_string(),
                "committed".into(),
                "194.00".into(),
                0,
                80
            ),
            (
                fx.cat_rent.to_string(),
                "committed".into(),
                "6000.00".into(),
                1,
                80
            ),
            (
                fx.cat_utilities.to_string(),
                "committed".into(),
                "550.00".into(),
                2,
                80
            ),
            (
                fx.cat_groceries.to_string(),
                "discretionary".into(),
                "3000.00".into(),
                3,
                80
            ),
            (
                fx.cat_dining.to_string(),
                "discretionary".into(),
                "1000.00".into(),
                4,
                90
            ),
        ]
    );

    // BG-06: exactly one BudgetDraftCreated event.
    let events = fx.spy.events().await;
    assert_eq!(events.len(), 1, "{}", "BG-06");
    let expected_id =
        BudgetId::try_from(Uuid::parse_str(body["id"].as_str().unwrap_or_default())?)?;
    assert_eq!(
        events[0],
        DomainEvent::Budget(BudgetEvent::BudgetDraftCreated {
            family_id: fx.family_id,
            budget_id: expected_id,
            year_month: YearMonth::from_ym(2027, 1)?,
            created_by: fx.owner.1,
            occurred_at: now,
        })
    );
    Ok(())
}

#[tokio::test]
async fn bg_03_empty_month_without_previous_budget_creates_zero_envelope_draft() -> Result<()> {
    let fx = Fixture::new().await?;
    // Keep only irregular/inactive/deleted recurring items (R5, R6, R7).
    fx.world.recurring.lock().await.retain(|item| {
        item.schedule().frequency() == PaymentFrequency::Irregular
            || !item.is_active()
            || item.is_deleted()
    });
    let (status, body) = fx
        .send(
            ts(2027, 5, 1, 9, 0),
            Method::POST,
            "/budget/2027/05",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "draft");
    assert_eq!(body["envelopes"], json!([]));
    assert_eq!(
        body["total_income_expected"],
        json!({ "amount": "0.00", "currency": "MDL" })
    );
    Ok(())
}

#[tokio::test]
async fn bg_04_create_draft_is_idempotent_for_draft_and_active_months() -> Result<()> {
    let fx = Fixture::new().await?;
    let draft = fx.create_draft_2027_01().await?;
    let draft_id = draft["id"].clone();

    // Replace draft envelopes with [Groceries 2500.00].
    let put_body = json!({
        "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
        "envelopes": [{
            "kind": "discretionary",
            "category_id": fx.cat_groceries,
            "limit_amount": { "amount": "2500.00", "currency": "MDL" },
            "order_index": 0
        }]
    });
    let (status, _) = fx
        .send(
            ts(2027, 1, 4, 9, 0),
            Method::PUT,
            "/budget/2027/01/envelopes",
            fx.owner.0,
            Some(put_body),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);

    let events_before = fx.spy.events().await.len();
    let (s1, b1) = fx
        .send(
            ts(2027, 1, 5, 9, 0),
            Method::POST,
            "/budget/2027/01",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(b1["id"], draft_id);
    assert_eq!(b1["status"], "draft");
    assert_eq!(b1["envelopes"].as_array().map(Vec::len), Some(1));

    let (s2, b2) = fx
        .send(
            ts(2027, 1, 5, 9, 0),
            Method::POST,
            "/budget/2026/12",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b2["status"], "active");
    assert_eq!(
        fx.spy.events().await.len(),
        events_before,
        "no event emitted"
    );
    Ok(())
}

#[tokio::test]
async fn bg_05_invalid_year_or_month_returns_422_and_padded_unpadded_match() -> Result<()> {
    let fx = Fixture::new().await?;
    let now = ts(2027, 1, 3, 9, 0);
    let valid_put = json!({
        "total_income_expected": { "amount": "0.00", "currency": "MDL" },
        "envelopes": []
    });
    for (method, path, body) in [
        (Method::POST, "/budget/2027/13", None),
        (Method::POST, "/budget/2027/0", None),
        (Method::POST, "/budget/2027/jan", None),
        (Method::POST, "/budget/1969/12", None),
        (Method::POST, "/budget/10000/01", None),
        (Method::GET, "/budget/2027/13", None),
        (Method::PUT, "/budget/2027/13/envelopes", Some(valid_put)),
        (Method::POST, "/budget/2027/13/approve", None),
    ] {
        let (status, resp) = fx.send(now, method, path, fx.owner.0, body).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {resp}");
        assert_eq!(resp["code"], "INVALID_YEAR_MONTH");
    }
    assert!(fx.spy.events().await.is_empty());

    // Unpadded "1" creates 2027-01; padded "01" returns 200 with the same id.
    let (s1, b1) = fx
        .send(now, Method::POST, "/budget/2027/1", fx.owner.0, None)
        .await?;
    assert_eq!(s1, StatusCode::CREATED);
    assert_eq!(b1["year_month"], "2027-01");
    let (s2, b2) = fx
        .send(now, Method::POST, "/budget/2027/01", fx.owner.0, None)
        .await?;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b2["id"], b1["id"]);
    let (s3, b3) = fx
        .send(now, Method::POST, "/budget/2027/12", fx.owner.0, None)
        .await?;
    assert_eq!(s3, StatusCode::CREATED);
    assert_eq!(b3["year_month"], "2027-12");
    Ok(())
}

#[tokio::test]
async fn bg_08_bg_25_missing_budget_returns_404_on_get_put_and_approve() -> Result<()> {
    let fx = Fixture::new().await?;
    let now = ts(2027, 3, 1, 9, 0);
    let put_body = json!({
        "total_income_expected": { "amount": "1000.00", "currency": "MDL" },
        "envelopes": []
    });
    for (method, path, body) in [
        (Method::GET, "/budget/2027/03", None),
        (Method::PUT, "/budget/2027/03/envelopes", Some(put_body)),
        (Method::POST, "/budget/2027/03/approve", None),
    ] {
        let (status, resp) = fx.send(now, method, path, fx.owner.0, body).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {resp}");
        assert_eq!(
            resp["code"], "BUDGET_NOT_FOUND",
            "{} / {}",
            "BG-08", "BG-25"
        );
    }
    assert!(fx.spy.events().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn bg_16_bg_23_bg_37_bg_38_put_envelopes_replaces_orders_and_accepts_system_categories()
-> Result<()> {
    let fx = Fixture::new().await?;
    fx.create_draft_2027_01().await?;
    let now = ts(2027, 1, 8, 10, 0);

    // BG-16 + BG-37: replace envelopes including system Healthcare category.
    let body = json!({
        "total_income_expected": { "amount": "26000.00", "currency": "MDL" },
        "envelopes": [
            { "kind": "committed", "category_id": fx.cat_rent, "limit_amount": { "amount": "6000.00", "currency": "MDL" }, "order_index": 0 },
            { "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "2500.00", "currency": "MDL" }, "order_index": 1, "alert_threshold_percent": 75 },
            { "kind": "discretionary", "category_id": fx.cat_transport, "limit_amount": { "amount": "0.00", "currency": "MDL" }, "order_index": 2 },
            { "kind": "discretionary", "category_id": fx.cat_sys_healthcare, "limit_amount": { "amount": "300.00", "currency": "MDL" }, "order_index": 3 }
        ]
    });
    let (status, resp) = fx
        .send(
            now,
            Method::PUT,
            "/budget/2027/01/envelopes",
            fx.owner.0,
            Some(body),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["total_income_expected"]["amount"], "26000.00");
    assert_eq!(
        resp["total_discretionary_limit"]["amount"], "2800.00",
        "{}",
        "BG-37"
    );
    assert_eq!(
        envelope_names_and_limits(&resp),
        vec![
            (
                fx.cat_rent.to_string(),
                "committed".into(),
                "6000.00".into(),
                0,
                80
            ),
            (
                fx.cat_groceries.to_string(),
                "discretionary".into(),
                "2500.00".into(),
                1,
                75
            ),
            (
                fx.cat_transport.to_string(),
                "discretionary".into(),
                "0.00".into(),
                2,
                80
            ),
            (
                fx.cat_sys_healthcare.to_string(),
                "discretionary".into(),
                "300.00".into(),
                3,
                80
            ),
        ]
    );

    // BG-23: out-of-order array returned sorted by order_index.
    let reordered = json!({
        "total_income_expected": { "amount": "26000.00", "currency": "MDL" },
        "envelopes": [
            { "kind": "discretionary", "category_id": fx.cat_dining, "limit_amount": { "amount": "1000.00", "currency": "MDL" }, "order_index": 2 },
            { "kind": "committed", "category_id": fx.cat_rent, "limit_amount": { "amount": "6000.00", "currency": "MDL" }, "order_index": 0 },
            { "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "3000.00", "currency": "MDL" }, "order_index": 1 }
        ]
    });
    let (s, _) = fx
        .send(
            now,
            Method::PUT,
            "/budget/2027/01/envelopes",
            fx.owner.0,
            Some(reordered),
        )
        .await?;
    assert_eq!(s, StatusCode::OK);
    let (_, fetched) = fx
        .send(now, Method::GET, "/budget/2027/01", fx.owner.0, None)
        .await?;
    let order: Vec<String> = fetched["envelopes"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .map(|e| e["category_id"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        order,
        vec![
            fx.cat_rent.to_string(),
            fx.cat_groceries.to_string(),
            fx.cat_dining.to_string()
        ],
        "{}",
        "BG-23"
    );

    // BG-38: negative order_index -> 422 INVALID_ENVELOPE; duplicates tie-broken by category name.
    let neg_order = json!({
        "total_income_expected": { "amount": "26000.00", "currency": "MDL" },
        "envelopes": [
            { "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "100.00", "currency": "MDL" }, "order_index": -1 }
        ]
    });
    let (s, err) = fx
        .send(
            now,
            Method::PUT,
            "/budget/2027/01/envelopes",
            fx.owner.0,
            Some(neg_order),
        )
        .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err["code"], "INVALID_ENVELOPE", "{}", "BG-38");

    let dup_order = json!({
        "total_income_expected": { "amount": "26000.00", "currency": "MDL" },
        "envelopes": [
            { "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "3000.00", "currency": "MDL" }, "order_index": 1 },
            { "kind": "committed", "category_id": fx.cat_utilities, "limit_amount": { "amount": "550.00", "currency": "MDL" }, "order_index": 0 },
            { "kind": "discretionary", "category_id": fx.cat_dining, "limit_amount": { "amount": "1000.00", "currency": "MDL" }, "order_index": 1 },
            { "kind": "committed", "category_id": fx.cat_rent, "limit_amount": { "amount": "6000.00", "currency": "MDL" }, "order_index": 0 }
        ]
    });
    let (s, resp) = fx
        .send(
            now,
            Method::PUT,
            "/budget/2027/01/envelopes",
            fx.owner.0,
            Some(dup_order),
        )
        .await?;
    assert_eq!(s, StatusCode::OK);
    let tied_order: Vec<String> = resp["envelopes"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .map(|e| e["category_id"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        tied_order,
        vec![
            fx.cat_rent.to_string(),
            fx.cat_utilities.to_string(),
            fx.cat_dining.to_string(),
            fx.cat_groceries.to_string(),
        ]
    );

    // BG-16: empty envelopes array accepted.
    let empty = json!({
        "total_income_expected": { "amount": "0.00", "currency": "MDL" },
        "envelopes": []
    });
    let (s, resp) = fx
        .send(
            now,
            Method::PUT,
            "/budget/2027/01/envelopes",
            fx.owner.0,
            Some(empty),
        )
        .await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(resp["envelopes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn bg_17_bg_18_bg_19_bg_20_bg_21_bg_22_bg_32_envelope_validation_guards() -> Result<()> {
    let fx = Fixture::new().await?;
    fx.create_draft_2027_01().await?;
    let now = ts(2027, 1, 8, 10, 0);

    // Add a soft-deleted category for BG-32.
    let deleted_cat = make_category(
        Some(fx.family_id),
        "OldTransport",
        CategoryKind::Expense,
        true,
    )?;
    let deleted_cat_id = deleted_cat.id();
    fx.world.categories.lock().await.push(deleted_cat);

    for (body, expected_status, expected_code, rule) in [
        // BG-17: duplicate category.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [
                    { "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "2000.00", "currency": "MDL" }, "order_index": 0 },
                    { "kind": "committed", "category_id": fx.cat_groceries, "limit_amount": { "amount": "500.00", "currency": "MDL" }, "order_index": 1 }
                ]
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "DUPLICATE_ENVELOPE_CATEGORY",
            "BG-17",
        ),
        // BG-18 (a): category of another family.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": fx.cat_x_food, "limit_amount": { "amount": "100.00", "currency": "MDL" }, "order_index": 0 }]
            }),
            StatusCode::NOT_FOUND,
            "CATEGORY_NOT_FOUND",
            "BG-18",
        ),
        // BG-18 (b): unknown category UUID.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": CategoryId::new_v4(), "limit_amount": { "amount": "100.00", "currency": "MDL" }, "order_index": 0 }]
            }),
            StatusCode::NOT_FOUND,
            "CATEGORY_NOT_FOUND",
            "BG-18",
        ),
        // BG-32: soft-deleted category.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": deleted_cat_id, "limit_amount": { "amount": "100.00", "currency": "MDL" }, "order_index": 0 }]
            }),
            StatusCode::GONE,
            "CATEGORY_DELETED",
            "BG-32",
        ),
        // BG-19: income category.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": fx.cat_salary, "limit_amount": { "amount": "100.00", "currency": "MDL" }, "order_index": 0 }]
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CATEGORY_KIND_MISMATCH",
            "BG-19",
        ),
        // BG-20 (a): negative limit_amount -> INVALID_ENVELOPE.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "-0.01", "currency": "MDL" }, "order_index": 0 }]
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_ENVELOPE",
            "BG-20",
        ),
        // BG-20 (c): negative income -> NEGATIVE_AMOUNT.
        (
            json!({
                "total_income_expected": { "amount": "-0.01", "currency": "MDL" },
                "envelopes": []
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "NEGATIVE_AMOUNT",
            "BG-20",
        ),
        // BG-21 (a): foreign currency limit.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "150.00", "currency": "EUR" }, "order_index": 0 }]
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CURRENCY_MISMATCH",
            "BG-21",
        ),
        // BG-21 (b): foreign currency income.
        (
            json!({
                "total_income_expected": { "amount": "1300.00", "currency": "EUR" },
                "envelopes": []
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CURRENCY_MISMATCH",
            "BG-21",
        ),
        // BG-22 (a): alert_threshold_percent = 0.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "100.00", "currency": "MDL" }, "order_index": 0, "alert_threshold_percent": 0 }]
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_ENVELOPE",
            "BG-22",
        ),
        // BG-22 (b): alert_threshold_percent = 101.
        (
            json!({
                "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
                "envelopes": [{ "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "100.00", "currency": "MDL" }, "order_index": 0, "alert_threshold_percent": 101 }]
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_ENVELOPE",
            "BG-22",
        ),
    ] {
        let (status, resp) = fx
            .send(
                now,
                Method::PUT,
                "/budget/2027/01/envelopes",
                fx.owner.0,
                Some(body),
            )
            .await?;
        assert_eq!(
            status, expected_status,
            "{rule} expected {expected_code}: {resp}"
        );
        assert_eq!(resp["code"], expected_code, "{rule}");
    }

    // BG-22 (c), (d), (e): alert_threshold_percent 1, 100, omitted -> 80.
    for (input_val, expected_val) in [(Some(1), 1), (Some(100), 100), (None, 80)] {
        let mut env = json!({
            "kind": "discretionary",
            "category_id": fx.cat_groceries,
            "limit_amount": { "amount": "0.00", "currency": "MDL" },
            "order_index": 0
        });
        if let Some(v) = input_val {
            env["alert_threshold_percent"] = json!(v);
        }
        let body = json!({
            "total_income_expected": { "amount": "0.00", "currency": "MDL" },
            "envelopes": [env]
        });
        let (status, resp) = fx
            .send(
                now,
                Method::PUT,
                "/budget/2027/01/envelopes",
                fx.owner.0,
                Some(body),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(
            resp["envelopes"][0]["alert_threshold_percent"],
            expected_val
        );
    }
    Ok(())
}

#[tokio::test]
async fn bg_24_bg_26_bg_27_bg_28_approve_transitions_locks_edits_and_emits_event() -> Result<()> {
    let fx = Fixture::new().await?;
    let draft = fx.create_draft_2027_01().await?;
    let approve_at = ts(2027, 1, 4, 8, 30);

    // BG-26 + BG-28: approve succeeds and emits BudgetApproved.
    let (status, approved) = fx
        .send(
            approve_at,
            Method::POST,
            "/budget/2027/01/approve",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "active", "{}", "BG-26");
    assert_eq!(approved["approved_by"], json!(fx.owner.1));
    assert_eq!(approved["approved_at"], "2027-01-04T08:30:00Z");

    let events = fx.spy.events().await;
    assert_eq!(events.len(), 2, "{}", "BG-28");
    assert_eq!(
        events[1],
        DomainEvent::Budget(BudgetEvent::BudgetApproved {
            family_id: fx.family_id,
            budget_id: BudgetId::try_from(Uuid::parse_str(
                draft["id"].as_str().unwrap_or_default()
            )?)?,
            year_month: YearMonth::from_ym(2027, 1)?,
            approved_by: fx.owner.1,
            occurred_at: approve_at,
        })
    );

    // BG-27: re-approving returns 409 BUDGET_ALREADY_ACTIVE and emits no event.
    let (s, err) = fx
        .send(
            ts(2027, 1, 5, 9, 0),
            Method::POST,
            "/budget/2027/01/approve",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(err["code"], "BUDGET_ALREADY_ACTIVE", "{}", "BG-27");
    assert_eq!(fx.spy.events().await.len(), 2);

    // BG-24: editing an active budget returns 409 BUDGET_ALREADY_ACTIVE.
    let put_body = json!({
        "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
        "envelopes": [{ "kind": "discretionary", "category_id": fx.cat_groceries, "limit_amount": { "amount": "3500.00", "currency": "MDL" }, "order_index": 0 }]
    });
    let (s, err) = fx
        .send(
            ts(2027, 1, 5, 9, 0),
            Method::PUT,
            "/budget/2026/12/envelopes",
            fx.owner.0,
            Some(put_body),
        )
        .await?;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(err["code"], "BUDGET_ALREADY_ACTIVE", "{}", "BG-27");
    Ok(())
}

#[tokio::test]
async fn bg_29_bg_30_bg_31_rbac_enforced_before_year_month_validation() -> Result<()> {
    let fx = Fixture::new().await?;
    fx.create_draft_2027_01().await?;
    let now = ts(2027, 1, 8, 10, 0);

    // BG-29: Owner, Member, Guest([ViewBudget]) can read.
    for reader in [fx.owner.0, fx.member, fx.guest_view] {
        let (status, _) = fx
            .send(now, Method::GET, "/budget/2027/01", reader, None)
            .await?;
        assert_eq!(status, StatusCode::OK);
    }

    // BG-30: Child, Guest([]), Guest([ViewLoans, ViewAllTransactions]) get 403 even on /2027/13.
    for denied in [fx.child, fx.guest_none, fx.guest_other_perms] {
        for path in ["/budget/2027/01", "/budget/2027/13"] {
            let (status, body) = fx.send(now, Method::GET, path, denied, None).await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "{} {path}: {body}", "BG-30");
            assert_eq!(body["code"], "INSUFFICIENT_ROLE");
        }
    }

    // BG-31: Member, Child, Guest(all 10 flags) cannot create, edit, or approve (even /2027/13).
    let put_body = json!({
        "total_income_expected": { "amount": "25000.00", "currency": "MDL" },
        "envelopes": []
    });
    let events_before = fx.spy.events().await.len();
    for writer in [fx.member, fx.child, fx.guest_all_perms] {
        for (method, path, body) in [
            (Method::POST, "/budget/2027/02", None),
            (
                Method::PUT,
                "/budget/2027/01/envelopes",
                Some(put_body.clone()),
            ),
            (Method::POST, "/budget/2027/01/approve", None),
            (Method::POST, "/budget/2027/13", None),
        ] {
            let (status, resp) = fx.send(now, method, path, writer, body).await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "{} {path}: {resp}", "BG-31");
            assert_eq!(resp["code"], "INSUFFICIENT_ROLE");
        }
    }
    assert_eq!(fx.spy.events().await.len(), events_before);
    Ok(())
}

#[tokio::test]
async fn bg_33_bg_34_seeding_dedupes_committed_over_discretionary_and_copies_previous_draft()
-> Result<()> {
    let fx = Fixture::new().await?;
    // BG-33: replace 2026-12 discretionary envelopes with Dining(0), Utilities(1), Groceries(5).
    let prev = MonthlyBudget::reconstitute(MonthlyBudgetParams {
        id: BudgetId::new_v4(),
        family_id: fx.family_id,
        year_month: YearMonth::from_ym(2026, 12)?,
        total_income_expected: NonNegativeMoney::new(dec!(25000.00), cur("MDL"))?,
        status: BudgetStatus::Active,
        envelopes: vec![
            BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
                id: BudgetEnvelopeId::new_v4(),
                category_id: fx.cat_dining,
                kind: EnvelopeKind::Discretionary,
                limit_amount: NonNegativeMoney::new(dec!(1000.00), cur("MDL"))?,
                order_index: 0,
                alert_threshold_percent: 90,
            }),
            BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
                id: BudgetEnvelopeId::new_v4(),
                category_id: fx.cat_utilities,
                kind: EnvelopeKind::Discretionary,
                limit_amount: NonNegativeMoney::new(dec!(400.00), cur("MDL"))?,
                order_index: 1,
                alert_threshold_percent: 80,
            }),
            BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
                id: BudgetEnvelopeId::new_v4(),
                category_id: fx.cat_groceries,
                kind: EnvelopeKind::Discretionary,
                limit_amount: NonNegativeMoney::new(dec!(3000.00), cur("MDL"))?,
                order_index: 5,
                alert_threshold_percent: 80,
            }),
        ],
        created_at: ts(2026, 12, 1, 0, 0),
        created_by: fx.owner.1,
        approved_at: Some(ts(2026, 12, 2, 0, 0)),
        approved_by: Some(fx.owner.1),
    });
    fx.world
        .budgets
        .lock()
        .await
        .insert((fx.family_id, YearMonth::from_ym(2026, 12)?), prev);

    let jan = fx.create_draft_2027_01().await?;
    assert_eq!(
        envelope_names_and_limits(&jan),
        vec![
            (
                fx.cat_insurance.to_string(),
                "committed".into(),
                "194.00".into(),
                0,
                80
            ),
            (
                fx.cat_rent.to_string(),
                "committed".into(),
                "6000.00".into(),
                1,
                80
            ),
            (
                fx.cat_utilities.to_string(),
                "committed".into(),
                "550.00".into(),
                2,
                80
            ),
            (
                fx.cat_dining.to_string(),
                "discretionary".into(),
                "1000.00".into(),
                3,
                90
            ),
            (
                fx.cat_groceries.to_string(),
                "discretionary".into(),
                "3000.00".into(),
                4,
                80
            ),
        ]
    );

    // BG-34: 2027-01 stays draft; seeding 2027-02 at 2027-02-01 (rate 19.50) copies from draft.
    let (status, feb) = fx
        .send(
            ts(2027, 2, 1, 9, 0),
            Method::POST,
            "/budget/2027/02",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::CREATED, "{}: {feb}", "BG-34");
    assert_eq!(feb["total_income_expected"]["amount"], "25000.00");
    assert_eq!(
        envelope_names_and_limits(&feb),
        vec![
            (
                fx.cat_insurance.to_string(),
                "committed".into(),
                "195.00".into(),
                0,
                80
            ),
            (
                fx.cat_rent.to_string(),
                "committed".into(),
                "6000.00".into(),
                1,
                80
            ),
            (
                fx.cat_utilities.to_string(),
                "committed".into(),
                "550.00".into(),
                2,
                80
            ),
            (
                fx.cat_dining.to_string(),
                "discretionary".into(),
                "1000.00".into(),
                3,
                90
            ),
            (
                fx.cat_groceries.to_string(),
                "discretionary".into(),
                "3000.00".into(),
                4,
                80
            ),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn bg_35_seeding_without_required_fx_rate_returns_422_with_missing_pairs() -> Result<()> {
    let fx = Fixture::new().await?;
    // (a) Clock 2027-01-01 -> no MDL/EUR rate dated <= 2027-01-01.
    let (status, err_a) = fx
        .send(
            ts(2027, 1, 1, 8, 0),
            Method::POST,
            "/budget/2027/01",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err_a}");
    assert_eq!(err_a["code"], "EXCHANGE_RATE_UNAVAILABLE");
    assert_eq!(err_a["missing_pairs"], json!(["EUR/MDL"]));
    assert!(fx.spy.events().await.is_empty());

    // Nothing stored.
    let (s, _) = fx
        .send(
            ts(2027, 1, 1, 8, 0),
            Method::GET,
            "/budget/2027/01",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // (b) Clock 2027-01-03 + active USD recurring item -> missing USD/MDL.
    fx.world.recurring.lock().await.push(make_recurring(
        fx.family_id,
        "Language course",
        RecurringKind::Subscription,
        PaymentFrequency::Monthly,
        None,
        dec!(30.00),
        "USD",
        fx.cat_transport,
        fx.account_id,
        None,
        true,
        false,
    )?);
    let (status, err_b) = fx
        .send(
            ts(2027, 1, 3, 9, 0),
            Method::POST,
            "/budget/2027/01",
            fx.owner.0,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err_b}");
    assert_eq!(err_b["code"], "EXCHANGE_RATE_UNAVAILABLE");
    assert_eq!(err_b["missing_pairs"], json!(["USD/MDL"]));
    assert!(fx.spy.events().await.is_empty());
    Ok(())
}
