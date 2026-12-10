//! Aurora DSQL read-only persistence adapter for [`ExchangeRateReader`].

use sqlx::{PgPool, types::Decimal};

use domain::{errors::DomainError, ledger::ExchangeRateReader, shared_kernel::CurrencyCode};

// Interim until Sprint 5 B3 (`FX-04`): direct pair only, latest official date, BNM before ECB.
// Selection never uses `fetched_at` (ADR-0016 amendment 2026-12-10).
const SELECT_LATEST_RATE_SQL: &str = "\
    SELECT rate \
    FROM exchange_rates \
    WHERE base_currency = $1 AND quote_currency = $2 \
    ORDER BY rate_date DESC, (provider = 'bnm') DESC \
    LIMIT 1";

/// Aurora DSQL read-only implementation of [`ExchangeRateReader`].
#[derive(Debug, Clone)]
pub struct DsqlExchangeRateReader {
    pool: PgPool,
}

impl DsqlExchangeRateReader {
    /// Creates a read-only exchange rate reader backed by `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl ExchangeRateReader for DsqlExchangeRateReader {
    async fn find_latest_rate(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
    ) -> Result<Option<Decimal>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only exchange rate tx", err))?;

        let rate = sqlx::query_scalar::<_, Decimal>(SELECT_LATEST_RATE_SQL)
            .bind(base_currency.as_str())
            .bind(quote_currency.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query latest exchange rate", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only exchange rate tx", err))?;

        Ok(rate)
    }
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}
