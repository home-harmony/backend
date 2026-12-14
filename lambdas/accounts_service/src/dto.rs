//! Wire DTOs for Payment Accounts HTTP endpoints.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use domain::{
    accounts::{
        AccountBalanceSnapshot, AccountKind, AccountName, BankName, LastFour, PaymentAccount,
    },
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, HexColor, MemberId, PositiveMoney, SignedMoney,
        SnapshotId, YearMonth,
    },
};

/// Query parameters for `GET /accounts`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListAccountsQuery {
    #[serde(default)]
    pub include_deleted: bool,
}

/// Raw query parameters for `GET /accounts/{id}/snapshots` parsed into RFC 9457 error codes.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListSnapshotsQuery {
    pub cursor: Option<String>,
    pub limit: Option<String>,
}

/// Request body for `POST /accounts`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateAccountRequest {
    pub name: String,
    pub kind: AccountKind,
    pub currency: String,
    #[serde(default)]
    pub opening_balance: Option<String>,
    #[serde(default)]
    pub credit_limit: Option<String>,
    #[serde(default)]
    pub last_four: Option<String>,
    #[serde(default)]
    pub bank_name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default = "default_included_in_budget")]
    pub included_in_budget: bool,
    #[serde(default)]
    pub owner_member_id: Option<MemberId>,
}

/// Request body for `PUT /accounts/{id}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateAccountRequest {
    pub name: String,
    #[serde(default)]
    pub credit_limit: Option<String>,
    #[serde(default)]
    pub last_four: Option<String>,
    #[serde(default)]
    pub bank_name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    pub included_in_budget: bool,
}

/// Response body for `POST /accounts`, `GET /accounts/{id}`, `PUT /accounts/{id}`,
/// and items of `GET /accounts`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountResponse {
    pub id: AccountId,
    pub family_id: FamilyId,
    pub owner_member_id: MemberId,
    pub name: AccountName,
    pub kind: AccountKind,
    pub currency: CurrencyCode,
    pub opening_balance: SignedMoney,
    pub current_balance: SignedMoney,
    pub credit_limit: Option<PositiveMoney>,
    pub last_four: Option<LastFour>,
    pub bank_name: Option<BankName>,
    pub color: Option<HexColor>,
    pub included_in_budget: bool,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body for `GET /accounts` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListAccountsResponse {
    pub items: Vec<AccountResponse>,
}

/// Response item for `GET /accounts/{id}/snapshots` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountSnapshotResponse {
    pub id: SnapshotId,
    pub account_id: AccountId,
    pub year_month: YearMonth,
    pub closing_balance: SignedMoney,
    pub computed_at: DateTime<Utc>,
    /// Watermark: ledger rows visible at `as_of` are folded into `closing_balance` (ADR-0006).
    pub as_of: DateTime<Utc>,
}

impl AccountResponse {
    /// Builds an [`AccountResponse`] with a live-derived `current_balance`.
    #[must_use]
    pub fn with_current_balance(account: &PaymentAccount, current_balance: SignedMoney) -> Self {
        Self {
            id: account.id(),
            family_id: account.family_id(),
            owner_member_id: account.owner_member_id(),
            name: account.name().clone(),
            kind: account.kind(),
            currency: account.currency().clone(),
            opening_balance: account.opening_balance().clone(),
            current_balance,
            credit_limit: account.credit_limit().cloned(),
            last_four: account.last_four().cloned(),
            bank_name: account.bank_name().cloned(),
            color: account.color().cloned(),
            included_in_budget: account.included_in_budget(),
            created_at: account.created_at(),
            deleted_at: account.deleted_at(),
        }
    }
}

impl From<&PaymentAccount> for AccountResponse {
    fn from(account: &PaymentAccount) -> Self {
        Self::with_current_balance(account, account.opening_balance().clone())
    }
}

impl From<&AccountBalanceSnapshot> for AccountSnapshotResponse {
    fn from(snapshot: &AccountBalanceSnapshot) -> Self {
        Self {
            id: snapshot.id(),
            account_id: snapshot.account_id(),
            year_month: snapshot.year_month(),
            closing_balance: snapshot.closing_balance().clone(),
            computed_at: snapshot.computed_at(),
            as_of: snapshot.as_of(),
        }
    }
}

fn default_included_in_budget() -> bool {
    true
}
