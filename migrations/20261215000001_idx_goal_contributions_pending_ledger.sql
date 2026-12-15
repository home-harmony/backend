-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_goal_contributions_pending_ledger ON goal_contributions (linked_transaction_id, ledger_failed_at, last_republished_at, created_at, id);
