//! Ledger Core bounded context: immutable `Transaction`s (record, amend, soft-delete),
//! `Category` taxonomy, ledger value objects and ports.
//!
//! Dependency rule: `ledger` imports `shared_kernel` and `accounts` only.

pub mod category;
pub mod errors;
pub mod events;
pub mod ports;
pub mod transaction;
pub mod value_objects;

pub use errors::LedgerError;
pub use events::LedgerEvent;

pub use category::{Category, CategoryParams, CreateCategoryParams, UpdateCategoryParams};
pub use ports::{
    AccountAccess, AccountAccessReader, AmendOutcome, CategoryRepository, DatedRate,
    ExchangeRateReader, FamilyCurrencyReader, ListedTransaction, MutationTargetState,
    RecordOutcome, RecordTransactionContext, ReverseLoanPaymentOutcome, TransactionListFilter,
    TransactionRepository,
};
pub use transaction::{
    AmendTransactionParams, AmendedPair, RecordCashWithdrawalParams, RecordExpenseParams,
    RecordGoalContributionTxParams, RecordIncomeParams, RecordLoanPaymentTxParams,
    RecordRecurringExpenseTxParams, RecordTransferParams, Transaction, TransactionCapabilities,
    TransactionIdempotencyPayload, TransactionParams, TransactionSource,
    authorize_account_recording, derive_goal_contribution_idempotency_key,
    derive_goal_contribution_reversal_idempotency_key, derive_loan_payment_idempotency_key,
    derive_recurring_record_idempotency_key, derive_recurring_record_reversal_idempotency_key,
    derive_reversal_idempotency_key, loan_payment_occurred_at, loan_payment_row_amounts,
};
pub use value_objects::{
    CategoryIcon, CategoryKind, CategoryName, MAX_TAGS_PER_TRANSACTION, Tag,
    TransactionDescription, TransactionKind, validate_tags,
};
