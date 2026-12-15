//! Goal contribution handlers (`GET/POST /goals/{id}/contributions`,
//! `POST /goals/{id}/contributions/{contribution_id}/reverse`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::{created, ok},
};
use domain::{
    errors::DomainError,
    ledger::{AccountAccess, AccountAccessReader},
    planning::{
        ContributionIdempotencyPayload, ContributionListFilter, ContributionNote, GoalContribution,
        PlanningError, RecordContributionInput, RecordContributionOutcome, SavingsGoalRepository,
    },
    shared_kernel::{
        AccountId, EventPublisher, FamilyId, GoalContributionId, GoalId, NonNegativeMoney,
        PositiveMoney,
    },
};
use infrastructure::db::pagination::{MAX_PAGE_SIZE, Page, PageCursor, PageLimit};

use super::{
    goals::load_live_goal, parse_path_contribution_id, parse_path_goal_id, parse_signed_money,
    publish_best_effort,
};
use crate::{
    app_state::AppState,
    dto::{GoalContributionResponse, ListContributionsQuery, RecordContributionRequest},
};

/// `POST /goals/{id}/contributions` — records a contribution (`ContributeToGoal`, `SG-11..18`,
/// `SG-22`, `SG-23`, `SG-32`). `201` when created, `200` on an exact replay of `idempotency_key`.
pub async fn post_contribution<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<RecordContributionRequest>,
) -> Response
where
    R: SavingsGoalRepository + 'static,
    A: AccountAccessReader + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + 'static,
{
    let id = match parse_path_goal_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match record_workflow(&state, &claims, id, req).await {
        Ok((StatusCode::CREATED, resp)) => created(resp).into_response(),
        Ok((_, resp)) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /goals/{id}/contributions` — contributions of one goal, newest first, keyset pagination
/// (`ViewGoals`, `SG-10`).
pub async fn get_contributions<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    query: Result<Query<ListContributionsQuery>, QueryRejection>,
) -> Response
where
    R: SavingsGoalRepository + 'static,
    A: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let id = match parse_path_goal_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_contributions_query(query) {
        Ok(parsed) => parsed,
        Err(err) => return err.into_response(),
    };
    match list_contributions_workflow(&*state.goal_repo, &claims, id, parsed).await {
        Ok(page) => ok(page).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /goals/{id}/contributions/{contribution_id}/reverse` — reverses the latest non-reversed
/// contribution (`ContributeToGoal` + `SG-19..21`, `SG-33`).
pub async fn post_reverse_contribution<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
    Path((raw_id, raw_contribution_id)): Path<(String, String)>,
) -> Response
where
    R: SavingsGoalRepository + 'static,
    A: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + 'static,
{
    let id = match parse_path_goal_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let contribution_id = match parse_path_contribution_id(&raw_contribution_id) {
        Ok(contribution_id) => contribution_id,
        Err(resp) => return *resp,
    };
    match reverse_workflow(&state, &claims, id, contribution_id).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn record_workflow<R, A, M, P>(
    state: &AppState<R, A, M, P>,
    claims: &AuthClaims,
    id: GoalId,
    req: RecordContributionRequest,
) -> Result<(StatusCode, GoalContributionResponse), DomainError>
where
    R: SavingsGoalRepository,
    A: AccountAccessReader,
    P: EventPublisher,
{
    let signed = parse_signed_money(&req.amount, "amount")?;
    let input = RecordContributionInput {
        amount: signed.clone(),
        contributed_date: req.contributed_date,
        source_account_id: req.source_account_id,
        note: req.note.clone(),
        idempotency_key: req.idempotency_key,
    };
    let parsed_note = ContributionNote::parse_optional(req.note);
    if !signed.is_positive() || parsed_note.is_err() {
        return Err(reject_invalid_input(state, claims, id, input).await);
    }
    let expected = ContributionIdempotencyPayload {
        goal_id: id,
        recorded_by: claims.member_id,
        amount: PositiveMoney::try_from(signed)?,
        contributed_date: req.contributed_date,
        source_account_id: req.source_account_id,
        note: parsed_note?,
    };
    let actor = claims.actor();
    let now = state.now();
    let (outcome, events) = state
        .goal_repo
        .record_contribution(
            claims.family_id,
            id,
            req.idempotency_key,
            &expected,
            move |goal, current_saved, source, destination| {
                goal.record_contribution_at(
                    actor,
                    current_saved,
                    source,
                    destination,
                    input.clone(),
                    now,
                )
            },
        )
        .await?;
    match outcome {
        RecordContributionOutcome::Created(contribution) => {
            publish_best_effort(&*state.publisher, &events).await;
            Ok((
                StatusCode::CREATED,
                GoalContributionResponse::from(&contribution),
            ))
        }
        RecordContributionOutcome::Replayed(contribution) => Ok((
            StatusCode::OK,
            GoalContributionResponse::from(&contribution),
        )),
    }
}

/// Non-positive amounts and oversized notes never reach the idempotency check: the aggregate runs
/// on a read copy of the goal so errors appear in the exact `SG-11` order without writing anything.
async fn reject_invalid_input<R, A, M, P>(
    state: &AppState<R, A, M, P>,
    claims: &AuthClaims,
    id: GoalId,
    input: RecordContributionInput,
) -> DomainError
where
    R: SavingsGoalRepository,
    A: AccountAccessReader,
{
    match validate_invalid_input(state, claims, id, input).await {
        Ok(()) => DomainError::Internal {
            message: "invalid goal contribution input passed validation".to_owned(),
        },
        Err(err) => err,
    }
}

async fn validate_invalid_input<R, A, M, P>(
    state: &AppState<R, A, M, P>,
    claims: &AuthClaims,
    id: GoalId,
    input: RecordContributionInput,
) -> Result<(), DomainError>
where
    R: SavingsGoalRepository,
    A: AccountAccessReader,
{
    let family_id = claims.family_id;
    let mut goal = state
        .goal_repo
        .find_by_id(family_id, id)
        .await?
        .ok_or(PlanningError::GoalNotFound { goal_id: id })?;
    let source =
        load_optional_account(&*state.account_reader, family_id, input.source_account_id).await?;
    let destination =
        load_optional_account(&*state.account_reader, family_id, goal.linked_account_id()).await?;
    let zero_saved = NonNegativeMoney::zero(goal.currency().clone());
    goal.record_contribution_at(
        claims.actor(),
        &zero_saved,
        source.as_ref(),
        destination.as_ref(),
        input,
        state.now(),
    )?;
    Ok(())
}

async fn reverse_workflow<R, A, M, P>(
    state: &AppState<R, A, M, P>,
    claims: &AuthClaims,
    id: GoalId,
    contribution_id: GoalContributionId,
) -> Result<GoalContributionResponse, DomainError>
where
    R: SavingsGoalRepository,
    P: EventPublisher,
{
    let actor = claims.actor();
    let now = state.now();
    let (contribution, events) = state
        .goal_repo
        .reverse_contribution(
            claims.family_id,
            id,
            contribution_id,
            move |goal, current_saved, latest_id, contribution, source| {
                goal.reverse_contribution_at(
                    actor,
                    current_saved,
                    latest_id,
                    contribution,
                    source,
                    now,
                )
            },
        )
        .await?;
    publish_best_effort(&*state.publisher, &events).await;
    Ok(GoalContributionResponse::from(&contribution))
}

struct ParsedContributionsQuery {
    filter: ContributionListFilter,
    limit: PageLimit,
}

async fn list_contributions_workflow<R: SavingsGoalRepository>(
    repo: &R,
    claims: &AuthClaims,
    id: GoalId,
    parsed: ParsedContributionsQuery,
) -> Result<Page<GoalContributionResponse>, DomainError> {
    load_live_goal(repo, claims.family_id, id).await?;
    let rows = repo
        .list_contributions_keyset(claims.family_id, id, parsed.filter)
        .await?;
    Ok(build_contribution_page(rows, parsed.limit))
}

fn build_contribution_page(
    rows: Vec<GoalContribution>,
    limit: PageLimit,
) -> Page<GoalContributionResponse> {
    let page = Page::from_limited_query_result(rows, limit, |entry| {
        (entry.created_at(), entry.id().into_inner())
    });
    Page {
        items: page
            .items
            .iter()
            .map(GoalContributionResponse::from)
            .collect(),
        next_cursor: page.next_cursor,
        has_more: page.has_more,
    }
}

fn parse_contributions_query(
    query: Result<Query<ListContributionsQuery>, QueryRejection>,
) -> Result<ParsedContributionsQuery, ApiError> {
    let Query(raw) = query.map_err(|err| {
        ApiError::problem(
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY_PARAM",
            err.body_text(),
        )
    })?;
    let cursor = raw
        .cursor
        .as_deref()
        .map(parse_contribution_cursor)
        .transpose()?;
    let limit = parse_contribution_limit(raw.limit.as_deref())?;
    let fetch_limit = u32::try_from(limit.query_limit_plus_one()).unwrap_or(MAX_PAGE_SIZE + 1);
    Ok(ParsedContributionsQuery {
        filter: ContributionListFilter {
            cursor,
            fetch_limit,
        },
        limit,
    })
}

fn parse_contribution_cursor(raw: &str) -> Result<GoalContributionId, ApiError> {
    let cursor = PageCursor::decode(raw).map_err(|_| invalid_cursor())?;
    GoalContributionId::try_from_uuid(cursor.id).map_err(|_| invalid_cursor())
}

fn parse_contribution_limit(raw: Option<&str>) -> Result<PageLimit, ApiError> {
    let value = match raw {
        Some(value) => value.parse::<u32>().map_err(|_| invalid_page_limit())?,
        None => MAX_PAGE_SIZE,
    };
    PageLimit::try_new(value).map_err(|_| invalid_page_limit())
}

async fn load_optional_account<A: AccountAccessReader>(
    reader: &A,
    family_id: FamilyId,
    account_id: Option<AccountId>,
) -> Result<Option<AccountAccess>, DomainError> {
    match account_id {
        Some(id) => reader.find_account_access(family_id, id).await,
        None => Ok(None),
    }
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
        "Invalid limit; expected integer between 1 and 50",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contribution_limit_defaults_to_fifty_and_rejects_out_of_range() {
        assert_eq!(parse_contribution_limit(None).unwrap().into_usize(), 50);
        assert_eq!(parse_contribution_limit(Some("1")).unwrap().into_usize(), 1);
        for raw in ["0", "51", "-1", "ten"] {
            assert!(parse_contribution_limit(Some(raw)).is_err(), "raw={raw}");
        }
    }
}
