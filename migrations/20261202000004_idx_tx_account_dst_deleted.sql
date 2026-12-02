-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_tx_account_dst_deleted ON ledger_transactions (family_id, destination_account_id, deleted_at);
