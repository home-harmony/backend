-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_tx_src_created ON ledger_transactions (family_id, source_account_id, created_at);
