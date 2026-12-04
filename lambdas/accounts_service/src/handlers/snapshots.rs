//! Payment Account Snapshots HTTP handler (`GET /accounts/{id}/snapshots`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Datelike;

use api::{
    auth::AuthClaims,
    errors::{ApiError, domain_error_response},
    response::ok,
};
use domain::{
    accounts::{AccountSnapshotRepository, PaymentAccountRepository},
    errors::DomainError,
    shared_kernel::{AccountId, YearMonth},
};
use infrastructure::db::pagination::{Page, PageCursor, PageLimit};

use super::parse_path_account_id;
use crate::{
    app_state::AppState,
    dto::{AccountSnapshotResponse, ListSnapshotsQuery},
};

const DEFAULT_SNAPSHOT_PAGE_LIMIT: u32 = 24;

struct ParsedSnapshotsQuery {
    before_month: Option<YearMonth>,
    limit: PageLimit,
}

/// `GET /accounts/{id}/snapshots` — returns keyset-paginated monthly closing balance snapshots.
pub async fn get_account_snapshots<R, S, M, P>(
    State(state): State<AppState<R, S, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    query: Result<Query<ListSnapshotsQuery>, QueryRejection>,
) -> Response
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let account_id = match parse_path_account_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_snapshots_query(query) {
        Ok(parsed) => parsed,
        Err(err) => return err.into_response(),
    };
    match list_snapshots_workflow(&state, &claims, account_id, parsed).await {
        Ok(page) => ok(page).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn list_snapshots_workflow<R, S, M, P>(
    state: &AppState<R, S, M, P>,
    claims: &AuthClaims,
    account_id: AccountId,
    parsed: ParsedSnapshotsQuery,
) -> Result<Page<AccountSnapshotResponse>, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
{
    let account = state
        .repo
        .find_by_id(claims.family_id, account_id)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    account.assert_can_view(claims.member_id, claims.role, &claims.permissions)?;
    if account.is_deleted() {
        return Err(DomainError::AccountDeleted { account_id });
    }
    let fetch_limit = u32::try_from(parsed.limit.query_limit_plus_one()).unwrap_or(51);
    let rows = state
        .snapshot_repo
        .list_for_account(
            claims.family_id,
            account_id,
            parsed.before_month,
            fetch_limit,
        )
        .await?;
    Ok(build_snapshot_page(rows, parsed.limit))
}

fn build_snapshot_page(
    rows: Vec<domain::accounts::AccountBalanceSnapshot>,
    limit: PageLimit,
) -> Page<AccountSnapshotResponse> {
    let page = Page::from_limited_query_result(rows, limit, |s| {
        (s.year_month().end_of_month_utc(), s.id().into_inner())
    });
    let items = page
        .items
        .iter()
        .map(AccountSnapshotResponse::from)
        .collect();
    Page {
        items,
        next_cursor: page.next_cursor,
        has_more: page.has_more,
    }
}

fn parse_snapshots_query(
    query: Result<Query<ListSnapshotsQuery>, QueryRejection>,
) -> Result<ParsedSnapshotsQuery, ApiError> {
    let Query(raw) = query.map_err(|err| {
        ApiError::problem(
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY_PARAM",
            err.body_text(),
        )
    })?;
    let before_month = raw
        .cursor
        .as_deref()
        .map(parse_snapshot_cursor)
        .transpose()?;
    let limit = parse_snapshot_limit(raw.limit.as_deref())?;
    Ok(ParsedSnapshotsQuery {
        before_month,
        limit,
    })
}

fn parse_snapshot_cursor(raw: &str) -> Result<YearMonth, ApiError> {
    let cursor = PageCursor::decode(raw).map_err(|_| invalid_cursor())?;
    YearMonth::from_ym(cursor.timestamp.year(), cursor.timestamp.month())
        .map_err(|_| invalid_cursor())
}

fn parse_snapshot_limit(raw: Option<&str>) -> Result<PageLimit, ApiError> {
    let value = match raw {
        Some(text) => text.parse::<u32>().map_err(|_| invalid_page_limit())?,
        None => DEFAULT_SNAPSHOT_PAGE_LIMIT,
    };
    PageLimit::try_new(value).map_err(|_| invalid_page_limit())
}

fn invalid_cursor() -> ApiError {
    ApiError::problem(
        StatusCode::BAD_REQUEST,
        "INVALID_CURSOR",
        "Invalid pagination cursor",
    )
}

fn invalid_page_limit() -> ApiError {
    ApiError::problem(
        StatusCode::BAD_REQUEST,
        "INVALID_PAGE_LIMIT",
        "Page limit must be an integer between 1 and 50",
    )
}
