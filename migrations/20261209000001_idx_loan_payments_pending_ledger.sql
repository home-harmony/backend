-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_loan_payments_pending_ledger ON debt_loan_payments (linked_transaction_id, ledger_failed_at, last_republished_at, created_at, id);
