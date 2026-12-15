//! Savings goal lifecycle handlers (`GET/POST /goals`, `GET/PUT/DELETE /goals/{id}`).

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
};

use api::{
    auth::AuthClaims,
    errors::{ApiJson, domain_error_response},
    response::{created, no_content, ok},
};
use domain::{
    errors::DomainError,
    ledger::{AccountAccess, AccountAccessReader},
    planning::{
        CreateGoalInput, PlanningError, SavingsGoal, SavingsGoalRepository, UpdateGoalInput,
    },
    shared_kernel::{AccountId, FamilyId, GoalId, NonNegativeMoney},
};

use super::{parse_path_goal_id, parse_signed_money};
use crate::{
    app_state::AppState,
    dto::{CreateGoalRequest, GoalResponse, ListGoalsResponse, UpdateGoalRequest},
};

/// `GET /goals` — lists non-deleted savings goals with derived progress (`ViewGoals`, `SG-24..29`).
pub async fn get_goals<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
) -> Response
where
    R: SavingsGoalRepository + 'static,
    A: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let today = state.now().date_naive();
    match list_workflow(&*state.goal_repo, claims.family_id, today).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /goals` — creates a savings goal (`ManageGoals`, `SG-01..06`, `SG-31`). Emits no event.
pub async fn post_goal<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateGoalRequest>,
) -> Response
where
    R: SavingsGoalRepository + 'static,
    A: AccountAccessReader + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    match create_workflow(&state, &claims, req).await {
        Ok(resp) => created(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /goals/{id}` — one non-deleted goal with derived progress (`ViewGoals`, `SG-10`, `SG-34`).
pub async fn get_goal<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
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
    let today = state.now().date_naive();
    match get_workflow(&*state.goal_repo, claims.family_id, id, today).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /goals/{id}` — replaces editable fields and optional status (`ManageGoals`, `SG-07..09`).
pub async fn put_goal<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<UpdateGoalRequest>,
) -> Response
where
    R: SavingsGoalRepository + 'static,
    A: AccountAccessReader + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let id = match parse_path_goal_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match update_workflow(&state, &claims, id, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `DELETE /goals/{id}` — soft-deletes a goal, keeping its contributions (`ManageGoals`, `SG-10`).
pub async fn delete_goal<R, A, M, P>(
    State(state): State<AppState<R, A, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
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
    let actor = claims.actor();
    let now = state.now();
    let result = state
        .goal_repo
        .update(claims.family_id, id, move |goal, _| {
            goal.soft_delete_at(actor, now)?;
            Ok(((), Vec::new()))
        })
        .await;
    match result {
        Ok(_) => no_content().into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// Loads live `id` of `family_id`; missing and soft-deleted both yield `GoalNotFound` (`SG-10`).
pub(super) async fn load_live_goal<R: SavingsGoalRepository>(
    repo: &R,
    family_id: FamilyId,
    id: GoalId,
) -> Result<SavingsGoal, DomainError> {
    let goal = repo
        .find_by_id(family_id, id)
        .await?
        .ok_or(PlanningError::GoalNotFound { goal_id: id })?;
    goal.ensure_not_deleted()?;
    Ok(goal)
}

async fn list_workflow<R: SavingsGoalRepository>(
    repo: &R,
    family_id: FamilyId,
    today: chrono::NaiveDate,
) -> Result<ListGoalsResponse, DomainError> {
    let rows = repo.list_for_family(family_id).await?;
    let items = rows
        .into_iter()
        .map(|(goal, saved)| GoalResponse::try_from_goal(&goal, saved, today))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ListGoalsResponse { items })
}

async fn get_workflow<R: SavingsGoalRepository>(
    repo: &R,
    family_id: FamilyId,
    id: GoalId,
    today: chrono::NaiveDate,
) -> Result<GoalResponse, DomainError> {
    let (goal, saved) = repo
        .find_with_saved(family_id, id)
        .await?
        .ok_or(PlanningError::GoalNotFound { goal_id: id })?;
    GoalResponse::try_from_goal(&goal, saved, today)
}

async fn create_workflow<R, A, M, P>(
    state: &AppState<R, A, M, P>,
    claims: &AuthClaims,
    req: CreateGoalRequest,
) -> Result<GoalResponse, DomainError>
where
    R: SavingsGoalRepository,
    A: AccountAccessReader,
{
    let target_amount = parse_signed_money(&req.target_amount, "target_amount")?;
    let linked_account = load_optional_account(
        &*state.account_reader,
        claims.family_id,
        req.linked_account_id,
    )
    .await?;
    let now = state.now();
    let input = CreateGoalInput {
        name: req.name,
        target_amount,
        target_date: req.target_date,
        linked_account_id: req.linked_account_id,
        color: req.color,
        icon: req.icon,
    };
    let goal = SavingsGoal::create_at(
        claims.family_id,
        claims.actor(),
        input,
        linked_account.as_ref(),
        now,
    )?;
    state.goal_repo.insert_new(&goal).await?;
    let zero_saved = NonNegativeMoney::zero(goal.currency().clone());
    GoalResponse::try_from_goal(&goal, zero_saved, now.date_naive())
}

async fn update_workflow<R, A, M, P>(
    state: &AppState<R, A, M, P>,
    claims: &AuthClaims,
    id: GoalId,
    req: UpdateGoalRequest,
) -> Result<GoalResponse, DomainError>
where
    R: SavingsGoalRepository,
    A: AccountAccessReader,
{
    let target_amount = parse_signed_money(&req.target_amount, "target_amount")?;
    let linked_account = load_optional_account(
        &*state.account_reader,
        claims.family_id,
        req.linked_account_id,
    )
    .await?;
    let input = UpdateGoalInput {
        name: req.name,
        target_amount,
        target_date: req.target_date,
        linked_account_id: req.linked_account_id,
        color: req.color,
        icon: req.icon,
        status: req.status,
    };
    let actor = claims.actor();
    let now = state.now();
    let updated = state
        .goal_repo
        .update(claims.family_id, id, |goal, current_saved| {
            goal.update_at(
                actor,
                input.clone(),
                current_saved,
                linked_account.as_ref(),
                now,
            )?;
            Ok(((goal.clone(), current_saved.clone()), Vec::new()))
        })
        .await?;
    let (goal, saved) = updated.value;
    GoalResponse::try_from_goal(&goal, saved, now.date_naive())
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
