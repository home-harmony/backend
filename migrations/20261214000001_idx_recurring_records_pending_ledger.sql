-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_recurring_records_pending_ledger ON recurring_payment_records (linked_transaction_id, ledger_failed_at, last_republished_at, created_at, id);
