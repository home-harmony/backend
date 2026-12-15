//! Aurora DSQL repository implementations for pure domain ports.

pub mod account_snapshot_repository;
mod budget_reads;
mod budget_repository;
pub mod category_repository;
pub mod exchange_rate_repository;
pub mod family_repository;
mod family_writes;
mod goal_contribution_sql;
mod goal_sweep_sql;
mod linked_card_balance;
mod linked_obligations_reader;
pub mod loan_kind_repository;
mod loan_payment_sql;
mod loan_payment_sweep_sql;
pub mod loan_repository;
pub mod payment_account_repository;
mod recurring_payment_repository;
mod recurring_record_sql;
mod recurring_sweep_sql;
mod repayment_plan_repository;
mod savings_goal_repository;
pub mod transaction_repository;

pub use account_snapshot_repository::DsqlAccountSnapshotRepository;
pub use budget_reads::{DsqlBudgetLoanReader, DsqlMonthlySpendingReader, DsqlSurplusReader};
pub use budget_repository::DsqlBudgetRepository;
pub use category_repository::DsqlCategoryRepository;
pub use exchange_rate_repository::DsqlExchangeRateRepository;
pub use family_repository::DsqlFamilyRepository;
pub use linked_obligations_reader::DsqlLinkedObligationsReader;
pub use loan_kind_repository::DsqlLoanKindRepository;
pub use loan_repository::DsqlLoanRepository;
pub use payment_account_repository::DsqlPaymentAccountRepository;
pub use recurring_payment_repository::{DsqlLoanLinkReader, DsqlRecurringPaymentRepository};
pub use savings_goal_repository::DsqlSavingsGoalRepository;
pub use transaction_repository::{DsqlAccountAccessReader, DsqlTransactionRepository};
