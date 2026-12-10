//! Aurora DSQL adapter for official exchange rates: [`ExchangeRateRepository`] (insert-only
//! store, `FX-05`) and [`ExchangeRateReader`] (dated lookup with the `FX-04` rule).
//!
//! Selection never uses `fetched_at` (ADR-0016 amendment 2026-12-10).

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgPool, types::Decimal};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    fx::{ExchangeRate, ExchangeRateRepository, RateProvider, cross_currency, lookup_rate},
    ledger::{DatedRate, ExchangeRateReader},
    shared_kernel::{CurrencyCode, ExchangeRateId},
};

/// Largest batch written in one transaction (`aurora-dsql.md`: ≤ 500 rows).
const MAX_BATCH: usize = 500;

const INSERT_RATE_SQL: &str = "\
    INSERT INTO exchange_rates \
        (id, provider, base_currency, quote_currency, rate, rate_date, fetched_at) \
    VALUES ($1, $2, $3, $4, $5, $6, $7) \
    ON CONFLICT (provider, base_currency, quote_currency, rate_date) DO NOTHING";

const LATEST_FOR_PROVIDER_SQL: &str = "\
    SELECT provider, base_currency, quote_currency, rate, rate_date \
    FROM exchange_rates \
    WHERE provider = $1 AND base_currency = $2 AND quote_currency = $3 AND rate_date <= $4 \
    ORDER BY rate_date DESC \
    LIMIT 1";

/// Aurora DSQL implementation of the exchange-rate ports.
#[derive(Debug, Clone)]
pub struct DsqlExchangeRateRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
struct RateRow {
    provider: String,
    base_currency: String,
    quote_currency: String,
    rate: Decimal,
    rate_date: NaiveDate,
}

impl DsqlExchangeRateRepository {
    /// Creates a repository backed by `pool` with the default OCC retry configuration.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            occ_config: OCCRetryConfig::default(),
        }
    }
}

impl ExchangeRateRepository for DsqlExchangeRateRepository {
    async fn store_all(&self, rates: &[ExchangeRate]) -> Result<u64, DomainError> {
        let fetched_at = Utc::now();
        let mut inserted = 0;
        for batch in rates.chunks(MAX_BATCH) {
            inserted += retry_on_occ(&self.occ_config, || {
                attempt_store(&self.pool, batch, fetched_at)
            })
            .await
            .map_err(|err| internal_err("Failed to store exchange rates", err))?;
        }
        Ok(inserted)
    }

    async fn find_candidates(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
        on_date: NaiveDate,
    ) -> Result<Vec<ExchangeRate>, DomainError> {
        let mdl = cross_currency();
        let mut pairs = vec![
            (base_currency, quote_currency),
            (quote_currency, base_currency),
            (&mdl, quote_currency),
            (&mdl, base_currency),
        ];
        pairs.retain(|(base, quote)| base != quote);
        pairs.dedup();

        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin exchange rate read tx", err))?;
        let mut rows = Vec::new();
        for (base, quote) in pairs {
            for provider in [RateProvider::Bnm, RateProvider::Ecb] {
                let row = sqlx::query_as::<_, RateRow>(LATEST_FOR_PROVIDER_SQL)
                    .bind(provider.as_str())
                    .bind(base.as_str())
                    .bind(quote.as_str())
                    .bind(on_date)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|err| internal_err("Failed to query exchange_rates", err))?;
                if let Some(row) = row {
                    rows.push(reconstitute(row)?);
                }
            }
        }
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit exchange rate read tx", err))?;
        Ok(rows)
    }
}

impl ExchangeRateReader for DsqlExchangeRateRepository {
    async fn find_rate(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
        on_date: NaiveDate,
    ) -> Result<Option<DatedRate>, DomainError> {
        let rows = self
            .find_candidates(base_currency, quote_currency, on_date)
            .await?;
        Ok(
            lookup_rate(&rows, base_currency, quote_currency, on_date).map(|found| DatedRate {
                rate: found.rate,
                rate_date: found.rate_date,
            }),
        )
    }
}

async fn attempt_store(
    pool: &PgPool,
    batch: &[ExchangeRate],
    fetched_at: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut inserted = 0;
    for rate in batch {
        let id: Uuid = ExchangeRateId::now_v7().into_inner();
        inserted += sqlx::query(INSERT_RATE_SQL)
            .bind(id)
            .bind(rate.provider().as_str())
            .bind(rate.base_currency().as_str())
            .bind(rate.quote_currency().as_str())
            .bind(rate.rate())
            .bind(rate.rate_date())
            .bind(fetched_at)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    tx.commit().await?;
    Ok(inserted)
}

fn reconstitute(row: RateRow) -> Result<ExchangeRate, DomainError> {
    ExchangeRate::new(
        RateProvider::try_from_str(&row.provider)?,
        CurrencyCode::try_new(row.base_currency.trim())?,
        CurrencyCode::try_new(row.quote_currency.trim())?,
        row.rate,
        row.rate_date,
    )
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}
