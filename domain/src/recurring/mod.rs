//! # Recurring Payments (`recurring`)
//!
//! Bills, subscriptions, rent and loan-bound insurance, their schedules and payment records
//! (`specs/domain/recurring-payments.md`, `RC-*`). Imports `shared_kernel`, `accounts` and `ledger`
//! only (ADR-0023 amendment 2026-12-14); a loan link is read through [`ports::LoanLinkReader`],
//! never from the `debt` module.
//!
//! Sprint 6 B1: registry, schedule, records, reversal and ledger sync. B2 adds the real
//! `LoanLinkReader` and the linked obligations.

pub mod errors;
pub mod events;
pub mod ports;
pub mod record;
pub mod recurring_payment;
pub mod schedule;
pub mod value_objects;

pub use errors::RecurringError;
pub use events::RecurringEvent;
pub use ports::{
    LinkedLoanStatus, LinkedLoanView, LoanLinkReader, PendingRecordLedgerization, RecordListFilter,
    RecordPaymentOutcome, RecordSweepClaim, RecurringListFilter, RecurringPaymentRepository,
};
pub use record::{
    MAX_LEDGER_ATTEMPTS, RecordIdempotencyPayload, RecordLedgerStatus, RecurringPaymentRecord,
    RecurringPaymentRecordParams,
};
pub use recurring_payment::{
    RecordPaymentInput, RecurringPayment, RecurringPaymentInput, RecurringPaymentParams,
    RecurringRefs, UpdateRecurringPaymentInput,
};
pub use schedule::{
    DueDay, FrequencyConfig, MAX_DUE_DAY, PaymentFrequency, RawDueDay, RawFrequencyConfig,
    Schedule, advance_due_date, first_due_date_on_or_after, monthly_share_of,
};
pub use value_objects::{RecurringKind, RecurringName, RecurringNotes};

/// Monthly share of `item` (`RC-09`): `monthly`, `/3`, `/12`, irregular `0`, half-even to 2 dp.
pub fn monthly_share(
    item: &RecurringPayment,
) -> Result<crate::shared_kernel::money::NonNegativeMoney, crate::errors::DomainError> {
    item.monthly_share()
}
