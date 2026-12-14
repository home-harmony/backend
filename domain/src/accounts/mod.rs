//! Payment Cards & Accounts bounded context: `PaymentAccount`, the watermarked
//! `AccountBalanceSnapshot` (ADR-0006), their value objects and ports.
//!
//! Dependency rule: `accounts` imports only `shared_kernel`. `LedgerMovement` lives in
//! [`ports`] as the read-model accounts needs from the ledger, so `ledger → accounts` stays the
//! only edge between the two contexts.

pub mod account_balance_snapshot;
pub mod errors;
pub mod events;
pub mod payment_account;
pub mod ports;
pub mod value_objects;

pub use errors::AccountsError;
pub use events::AccountsEvent;

pub use account_balance_snapshot::{
    AccountBalanceSnapshot, AccountBalanceSnapshotParams, WATERMARK_LAG, compute_snapshots_forward,
    derive_current_balance, ensure_month_closed,
};
pub use payment_account::{
    PaymentAccount, PaymentAccountParams, RegisterAccountParams, UpdateAccountParams,
};
pub use ports::{
    AccountSnapshotRepository, BalanceInputs, LedgerMovement, PaymentAccountRepository,
    RebuildInputs, RebuildScope, StaleSnapshotAccount,
};
pub use value_objects::{AccountKind, AccountName, BankName, LastFour};
