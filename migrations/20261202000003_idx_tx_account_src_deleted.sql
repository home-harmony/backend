-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_tx_account_src_deleted ON ledger_transactions (family_id, source_account_id, deleted_at);
