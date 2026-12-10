//! Cross-currency FX spread enrichment for transaction responses (`LD-10`).

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use rust_decimal::Decimal;

use domain::{
    errors::DomainError,
    ledger::{ExchangeRateReader, FamilyCurrencyReader, Transaction},
    shared_kernel::{CurrencyCode, FamilyId},
};

use crate::dto::TransactionResponse;

/// Enriches a single [`Transaction`] with `implied_rate` and `fx_spread`, making zero
/// currency or exchange-rate queries when `destination_amount` is absent.
pub(super) async fn enrich_transaction<M, E>(
    currency_reader: &M,
    rate_reader: &E,
    family_id: FamilyId,
    tx: &Transaction,
) -> Result<TransactionResponse, DomainError>
where
    M: FamilyCurrencyReader,
    E: ExchangeRateReader,
{
    let enriched = enrich_transactions(
        currency_reader,
        rate_reader,
        family_id,
        std::slice::from_ref(tx),
    )
    .await?;
    Ok(enriched
        .into_iter()
        .next()
        .unwrap_or_else(|| TransactionResponse::from(tx)))
}

/// Enriches a slice of [`Transaction`]s with `implied_rate` and `fx_spread`.
///
/// Makes zero reader calls when no transaction in `txs` is cross-currency, and otherwise
/// fetches `home_currency` once and each distinct non-home currency rate once (zero N+1).
pub(super) async fn enrich_transactions<M, E>(
    currency_reader: &M,
    rate_reader: &E,
    family_id: FamilyId,
    txs: &[Transaction],
) -> Result<Vec<TransactionResponse>, DomainError>
where
    M: FamilyCurrencyReader,
    E: ExchangeRateReader,
{
    if !txs.iter().any(|tx| tx.destination_amount().is_some()) {
        return Ok(txs.iter().map(TransactionResponse::from).collect());
    }
    let Some(home_currency) = currency_reader.find_home_currency(family_id).await? else {
        return Ok(txs.iter().map(TransactionResponse::from).collect());
    };
    let quote_currencies = collect_quote_currencies(txs, &home_currency);
    let rates = load_exchange_rates(rate_reader, &home_currency, &quote_currencies).await?;
    Ok(txs
        .iter()
        .map(|tx| {
            let spread = tx.fx_spread(&home_currency, &rates);
            TransactionResponse::from_transaction(tx, spread)
        })
        .collect())
}

fn collect_quote_currencies(
    txs: &[Transaction],
    home_currency: &CurrencyCode,
) -> BTreeSet<CurrencyCode> {
    let mut quotes = BTreeSet::new();
    for tx in txs {
        let Some(dest) = tx.destination_amount() else {
            continue;
        };
        insert_if_foreign(&mut quotes, tx.amount().currency(), home_currency);
        insert_if_foreign(&mut quotes, dest.currency(), home_currency);
    }
    quotes
}

fn insert_if_foreign(
    quotes: &mut BTreeSet<CurrencyCode>,
    currency: &CurrencyCode,
    home_currency: &CurrencyCode,
) {
    if currency != home_currency {
        quotes.insert(currency.clone());
    }
}

async fn load_exchange_rates<E: ExchangeRateReader>(
    rate_reader: &E,
    home_currency: &CurrencyCode,
    quotes: &BTreeSet<CurrencyCode>,
) -> Result<BTreeMap<CurrencyCode, Decimal>, DomainError> {
    // The spread compares against today's official rate (the latest on or before today, FX-04).
    let today = Utc::now().date_naive();
    let mut rates = BTreeMap::new();
    for quote in quotes {
        if let Some(found) = rate_reader.find_rate(home_currency, quote, today).await? {
            rates.insert(quote.clone(), found.rate);
        }
    }
    Ok(rates)
}
