//! Ledger Transactions HTTP handlers (`POST /transactions`).

use axum::{
    extract::State,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use api::{
    auth::AuthClaims,
    errors::{ApiJson, domain_error_response},
    response::{created, ok},
};
use domain::{
    entities::{
        Category, RecordExpenseParams, RecordIncomeParams, RecordTransferParams, Transaction,
        TransactionIdempotencyPayload,
    },
    errors::DomainError,
    events::DomainEvent,
    ports::{
        AccountAccess, EventPublisher, RecordOutcome, RecordTransactionContext,
        TransactionRepository,
    },
    value_objects::{
        AccountId, CategoryId, CurrencyCode, PositiveMoney, Tag, TransactionDescription,
        TransactionKind, validate_tags,
    },
};

use super::{parse_numeric_19_4, publish_best_effort};
use crate::{
    app_state::AppState,
    dto::{CreateTransactionRequest, MoneyInput, TransactionResponse},
};

struct ParsedTransactionInput {
    kind: TransactionKind,
    amount: PositiveMoney,
    destination_amount: Option<PositiveMoney>,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    category_id: Option<CategoryId>,
    tags: Vec<Tag>,
    description: Option<TransactionDescription>,
    occurred_at: DateTime<Utc>,
    idempotency_key: Uuid,
}

enum RecordHttpResult {
    Created(TransactionResponse),
    Replayed(TransactionResponse),
}

impl ParsedTransactionInput {
    fn to_idempotency_payload(&self) -> TransactionIdempotencyPayload {
        TransactionIdempotencyPayload {
            kind: self.kind,
            amount: self.amount.clone(),
            destination_amount: self.destination_amount.clone(),
            source_account_id: self.source_account_id,
            destination_account_id: self.destination_account_id,
            category_id: self.category_id,
            tags: self.tags.clone(),
            description: self.description.clone(),
            occurred_at: self.occurred_at,
        }
    }
}

/// `POST /transactions` — records an income, expense, transfer, or cash withdrawal transaction.
pub async fn post_transactions<C, T, M, P>(
    State(state): State<AppState<C, T, M, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateTransactionRequest>,
) -> Response
where
    C: Send + Sync + 'static,
    T: TransactionRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    match record_transaction_workflow(&state, &claims, req).await {
        Ok(RecordHttpResult::Created(resp)) => created(resp).into_response(),
        Ok(RecordHttpResult::Replayed(resp)) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn record_transaction_workflow<C, T, M, P>(
    state: &AppState<C, T, M, P>,
    claims: &AuthClaims,
    req: CreateTransactionRequest,
) -> Result<RecordHttpResult, DomainError>
where
    T: TransactionRepository,
    P: EventPublisher,
{
    let input = parse_transaction_input(req)?;
    let expected = input.to_idempotency_payload();
    let (outcome, events) = state
        .tx_repo
        .record(
            claims.family_id,
            input.idempotency_key,
            &expected,
            input.source_account_id,
            input.destination_account_id,
            input.category_id,
            |ctx| build_transaction(claims, &input, ctx),
        )
        .await?;
    match outcome {
        RecordOutcome::Created(tx) => {
            publish_best_effort(&*state.publisher, &events).await;
            Ok(RecordHttpResult::Created(TransactionResponse::from(&tx)))
        }
        RecordOutcome::Replayed(tx) => {
            Ok(RecordHttpResult::Replayed(TransactionResponse::from(&tx)))
        }
    }
}

fn parse_transaction_input(
    req: CreateTransactionRequest,
) -> Result<ParsedTransactionInput, DomainError> {
    validate_creatable_kind(req.kind)?;
    let amount = parse_positive_money(&req.amount, "amount")?;
    let destination_amount = req
        .destination_amount
        .as_ref()
        .map(|raw| parse_positive_money(raw, "destination_amount"))
        .transpose()?;
    validate_account_and_dest_shape(
        req.kind,
        req.source_account_id,
        req.destination_account_id,
        destination_amount.is_some(),
    )?;
    let tags = validate_tags(&req.tags)?;
    let description = req
        .description
        .map(TransactionDescription::try_new)
        .transpose()?;
    Ok(ParsedTransactionInput {
        kind: req.kind,
        amount,
        destination_amount,
        source_account_id: req.source_account_id,
        destination_account_id: req.destination_account_id,
        category_id: req.category_id,
        tags,
        description,
        occurred_at: req.occurred_at,
        idempotency_key: req.idempotency_key,
    })
}

fn validate_creatable_kind(kind: TransactionKind) -> Result<(), DomainError> {
    if matches!(
        kind,
        TransactionKind::Reversal | TransactionKind::LoanPayment
    ) {
        return Err(DomainError::InvariantViolation {
            message: format!("Transaction kind '{kind}' cannot be created via POST /transactions"),
        });
    }
    Ok(())
}

fn validate_account_and_dest_shape(
    kind: TransactionKind,
    source: Option<AccountId>,
    destination: Option<AccountId>,
    has_destination_amount: bool,
) -> Result<(), DomainError> {
    match kind {
        TransactionKind::Income => {
            validate_single_leg(destination.is_some() && source.is_none(), has_destination_amount, "Income requires destination_account_id and forbids source_account_id")
        }
        TransactionKind::Expense => {
            validate_single_leg(source.is_some() && destination.is_none(), has_destination_amount, "Expense requires source_account_id and forbids destination_account_id")
        }
        TransactionKind::Transfer | TransactionKind::CashWithdrawal => {
            validate_two_leg(source.is_some() && destination.is_some())
        }
        TransactionKind::Reversal | TransactionKind::LoanPayment => {
            validate_creatable_kind(kind)
        }
    }
}

fn validate_single_leg(
    valid_accounts: bool,
    has_destination_amount: bool,
    message: &str,
) -> Result<(), DomainError> {
    if has_destination_amount {
        return Err(DomainError::SameCurrencyDestinationForbidden);
    }
    if !valid_accounts {
        return Err(DomainError::InvariantViolation {
            message: message.to_owned(),
        });
    }
    Ok(())
}

fn validate_two_leg(valid_accounts: bool) -> Result<(), DomainError> {
    if !valid_accounts {
        return Err(DomainError::InvariantViolation {
            message: "Transfer and cash_withdrawal require both source_account_id and destination_account_id".to_owned(),
        });
    }
    Ok(())
}

fn parse_positive_money(input: &MoneyInput, field: &str) -> Result<PositiveMoney, DomainError> {
    let amount = parse_numeric_19_4(&input.amount, field)?;
    let currency = CurrencyCode::try_new(input.currency.as_str())?;
    PositiveMoney::new(amount, currency)
}

fn build_transaction(
    claims: &AuthClaims,
    input: &ParsedTransactionInput,
    ctx: &RecordTransactionContext,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    match input.kind {
        TransactionKind::Income => build_income(claims, input, ctx),
        TransactionKind::Expense => build_expense(claims, input, ctx),
        TransactionKind::Transfer => build_two_account(claims, input, ctx, false),
        TransactionKind::CashWithdrawal => build_two_account(claims, input, ctx, true),
        TransactionKind::Reversal | TransactionKind::LoanPayment => {
            validate_creatable_kind(input.kind)?;
            Err(DomainError::InvariantViolation {
                message: "Unsupported transaction kind".to_owned(),
            })
        }
    }
}

fn build_income(
    claims: &AuthClaims,
    input: &ParsedTransactionInput,
    ctx: &RecordTransactionContext,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    let destination_account =
        require_loaded_account(input.destination_account_id, ctx.destination_account.as_ref())?;
    let category = resolve_loaded_category(input.category_id, ctx.category.as_ref())?;
    Transaction::record_income(RecordIncomeParams {
        family_id: claims.family_id,
        caller_member_id: claims.member_id,
        caller_role: claims.role,
        caller_permissions: &claims.permissions,
        destination_account,
        category,
        amount: input.amount.clone(),
        tags: input.tags.clone(),
        description: input.description.clone(),
        occurred_at: input.occurred_at,
        idempotency_key: input.idempotency_key,
    })
}

fn build_expense(
    claims: &AuthClaims,
    input: &ParsedTransactionInput,
    ctx: &RecordTransactionContext,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    let source_account =
        require_loaded_account(input.source_account_id, ctx.source_account.as_ref())?;
    let category = resolve_loaded_category(input.category_id, ctx.category.as_ref())?;
    Transaction::record_expense(RecordExpenseParams {
        family_id: claims.family_id,
        caller_member_id: claims.member_id,
        caller_role: claims.role,
        caller_permissions: &claims.permissions,
        source_account,
        category,
        amount: input.amount.clone(),
        tags: input.tags.clone(),
        description: input.description.clone(),
        occurred_at: input.occurred_at,
        idempotency_key: input.idempotency_key,
    })
}

fn build_two_account(
    claims: &AuthClaims,
    input: &ParsedTransactionInput,
    ctx: &RecordTransactionContext,
    is_cash_withdrawal: bool,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    let source_account =
        require_loaded_account(input.source_account_id, ctx.source_account.as_ref())?;
    let destination_account =
        require_loaded_account(input.destination_account_id, ctx.destination_account.as_ref())?;
    let category = resolve_loaded_category(input.category_id, ctx.category.as_ref())?;
    let params = RecordTransferParams {
        family_id: claims.family_id,
        caller_member_id: claims.member_id,
        caller_role: claims.role,
        caller_permissions: &claims.permissions,
        source_account,
        destination_account,
        category,
        amount: input.amount.clone(),
        destination_amount: input.destination_amount.clone(),
        tags: input.tags.clone(),
        description: input.description.clone(),
        occurred_at: input.occurred_at,
        idempotency_key: input.idempotency_key,
    };
    if is_cash_withdrawal {
        Transaction::record_cash_withdrawal(params)
    } else {
        Transaction::record_transfer(params)
    }
}

fn require_loaded_account(
    expected_id: Option<AccountId>,
    loaded: Option<&AccountAccess>,
) -> Result<&AccountAccess, DomainError> {
    let account_id = expected_id.ok_or_else(|| DomainError::InvariantViolation {
        message: "Missing required account identifier".to_owned(),
    })?;
    loaded.ok_or(DomainError::AccountNotFound { account_id })
}

fn resolve_loaded_category(
    expected_id: Option<CategoryId>,
    loaded: Option<&Category>,
) -> Result<Option<&Category>, DomainError> {
    let Some(category_id) = expected_id else {
        return Ok(None);
    };
    loaded
        .map(Some)
        .ok_or(DomainError::CategoryNotFound { category_id })
}
