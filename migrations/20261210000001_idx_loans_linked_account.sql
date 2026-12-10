-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_loans_linked_account ON debt_loans (family_id, linked_account_id);
