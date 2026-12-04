//! Domain entities — aggregate roots and their child entities.
//!
//! Each aggregate root enforces its own invariants via methods.
//! No entity depends on infrastructure (database, HTTP).

pub mod account_balance_snapshot;
pub mod category;
pub mod family;
pub mod payment_account;
pub mod transaction;

pub use account_balance_snapshot::{
    AccountBalanceSnapshot, AccountBalanceSnapshotParams, WATERMARK_LAG, compute_snapshots_forward,
    derive_current_balance, ensure_month_closed,
};
pub use category::{Category, CategoryParams, CreateCategoryParams, UpdateCategoryParams};
pub use family::{
    Family, FamilyMember, FamilyMemberParams, FamilyParams, HashedInviteTokenParams, InviteToken,
    InviteTokenParams,
};
pub use payment_account::{
    PaymentAccount, PaymentAccountParams, RegisterAccountParams, UpdateAccountParams,
};
pub use transaction::{
    AmendTransactionParams, AmendedPair, RecordCashWithdrawalParams, RecordExpenseParams,
    RecordIncomeParams, RecordTransferParams, Transaction, TransactionCapabilities,
    TransactionIdempotencyPayload, TransactionParams, derive_reversal_idempotency_key,
};
