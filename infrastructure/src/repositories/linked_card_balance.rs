//! Ledger-derived balance of a card account linked to a loan (ADR-0014 revision 2026-12-10,
//! `LN-25`, `LN-26`): the Sprint 3 balance read (latest snapshot + watermark formula) run inside
//! the caller's transaction.

use sqlx::PgConnection;

use domain::{
    accounts::derive_current_balance,
    shared_kernel::{AccountId, FamilyId, SignedMoney},
};

use super::account_snapshot_repository::fetch_balance_inputs;
use super::loan_repository::TxFailure;
use super::payment_account_repository::fetch_account_in_tx;

/// Current signed balance of `account_id` (negative = debt), or `None` when the account is not
/// in `family_id`. Soft-deleted accounts are included: their ledger history still counts.
pub(super) async fn read_card_balance(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<Option<SignedMoney>, TxFailure> {
    let Some(account) = fetch_account_in_tx(conn, family_id, account_id).await? else {
        return Ok(None);
    };
    let account = account?;
    let inputs = fetch_balance_inputs(conn, family_id, account_id).await??;
    let balance =
        derive_current_balance(&account, inputs.latest_snapshot.as_ref(), &inputs.movements)?;
    Ok(Some(balance))
}
