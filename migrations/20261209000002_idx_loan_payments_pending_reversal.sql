-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_loan_payments_pending_reversal ON debt_loan_payments (reversal_transaction_id, ledger_failed_at, last_republished_at, created_at, id);
