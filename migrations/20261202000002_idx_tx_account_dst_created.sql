-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_tx_account_dst_created ON ledger_transactions (family_id, destination_account_id, created_at);
