-- no-transaction
CREATE INDEX ASYNC IF NOT EXISTS idx_repayment_plans_family ON debt_repayment_plans (family_id, strategy, generated_at, id);
