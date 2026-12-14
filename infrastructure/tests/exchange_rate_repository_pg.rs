//! Layer 2a PostgreSQL 16 tests for [`DsqlExchangeRateRepository`]
//! (`specs/domain/exchange-rates.md` `FX-05`; Sprint 5 B3).
//!
//! Run with Docker active: `cargo test -p infrastructure -- --ignored`

use anyhow::Result;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sqlx::{PgPool, postgres::PgPoolOptions};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    fx::{ExchangeRate, ExchangeRateRepository, RateProvider},
    ledger::{DatedRate, ExchangeRateReader},
    shared_kernel::CurrencyCode,
};
use infrastructure::{
    db::migrations::run_postgres_migrations, repositories::DsqlExchangeRateRepository,
};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn fx_05_store_all_is_insert_only_and_reports_the_inserted_count() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlExchangeRateRepository::new(pool.clone());
    let day = d(10);

    let first = rate(RateProvider::Bnm, "MDL", "EUR", dec!(19.35), day)?;
    assert_eq!(repo.store_all(std::slice::from_ref(&first)).await?, 1);
    assert_eq!(repo.store_all(std::slice::from_ref(&first)).await?, 0);
    let changed = rate(RateProvider::Bnm, "MDL", "EUR", dec!(19.99), day)?;
    assert_eq!(repo.store_all(&[changed]).await?, 0);
    let ecb = rate(RateProvider::Ecb, "MDL", "EUR", dec!(19.40), day)?;
    assert_eq!(repo.store_all(&[ecb]).await?, 1);

    let rows: Vec<(Uuid, String, Decimal)> =
        sqlx::query_as("SELECT id, provider, rate FROM exchange_rates ORDER BY provider")
            .fetch_all(&pool)
            .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0].1.as_str(), rows[0].2), ("bnm", dec!(19.35)));
    assert_eq!((rows[1].1.as_str(), rows[1].2), ("ecb", dec!(19.40)));
    assert!(rows.iter().all(|(id, _, _)| id.get_version_num() == 7));
    Ok(())
}

/// The adapter's reads feed the `FX-04` rule: direct (bnm first), inverse and cross via MDL,
/// each on or before the requested date.
#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn exchange_rate_reader_applies_the_lookup_rule_to_stored_rows() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlExchangeRateRepository::new(pool);
    repo.store_all(&[
        rate(RateProvider::Bnm, "MDL", "EUR", dec!(19.30), d(8))?,
        rate(RateProvider::Bnm, "MDL", "EUR", dec!(19.35), d(10))?,
        rate(RateProvider::Ecb, "MDL", "EUR", dec!(19.40), d(10))?,
        rate(RateProvider::Bnm, "MDL", "USD", dec!(18.40), d(10))?,
        rate(RateProvider::Bnm, "MDL", "RON", dec!(4.05), d(9))?,
        rate(RateProvider::Ecb, "USD", "EUR", dec!(1.0512), d(9))?,
    ])
    .await?;

    let find = |base: &'static str, quote: &'static str, day: u32| {
        let repo = &repo;
        async move {
            repo.find_rate(&c(base)?, &c(quote)?, d(day))
                .await
                .map_err(anyhow::Error::from)
        }
    };
    assert_eq!(find("MDL", "EUR", 10).await?, Some(dated(dec!(19.35), 10)));
    assert_eq!(find("MDL", "EUR", 9).await?, Some(dated(dec!(19.30), 8)));
    assert_eq!(find("MDL", "EUR", 7).await?, None);
    assert_eq!(
        find("EUR", "MDL", 10).await?,
        Some(dated(dec!(0.05167959), 10))
    );
    assert_eq!(find("USD", "EUR", 10).await?, Some(dated(dec!(1.0512), 9)));
    assert_eq!(
        find("RON", "USD", 10).await?,
        Some(dated(dec!(4.54320988), 9))
    );
    assert_eq!(find("MDL", "GBP", 10).await?, None);
    Ok(())
}

fn dated(rate: Decimal, day: u32) -> DatedRate {
    DatedRate {
        rate,
        rate_date: d(day),
    }
}

fn rate(
    provider: RateProvider,
    base: &str,
    quote: &str,
    value: Decimal,
    day: NaiveDate,
) -> Result<ExchangeRate> {
    Ok(ExchangeRate::new(
        provider,
        c(base)?,
        c(quote)?,
        value,
        day,
    )?)
}

fn c(code: &str) -> Result<CurrencyCode> {
    Ok(CurrencyCode::try_new(code)?)
}

fn d(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, day).unwrap_or(NaiveDate::MIN)
}

async fn start_migrated_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await?;
    run_postgres_migrations(&pool).await?;
    Ok((container, pool))
}
