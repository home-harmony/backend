//! Ledger Categories HTTP handlers (`GET/POST /categories`, `PUT/DELETE /categories/{id}`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::{created, no_content, ok},
};
use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::{
        Category, CategoryIcon, CategoryName, CategoryRepository, CreateCategoryParams,
        UpdateCategoryParams,
    },
    shared_kernel::{CategoryId, EventPublisher, HexColor},
};

use super::{parse_path_category_id, publish_best_effort};
use crate::{
    app_state::AppState,
    dto::{
        CategoryResponse, CreateCategoryRequest, ListCategoriesQuery, ListCategoriesResponse,
        UpdateCategoryRequest,
    },
};

struct ParsedCategoryUpdate {
    name: CategoryName,
    icon: Option<CategoryIcon>,
    color: Option<HexColor>,
}

/// `GET /categories` — lists global system and family custom categories.
pub async fn get_categories<C, T, M, E, P>(
    State(state): State<AppState<C, T, M, E, P>>,
    claims: AuthClaims,
    query: Result<Query<ListCategoriesQuery>, QueryRejection>,
) -> Response
where
    C: CategoryRepository + Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let params = match query {
        Ok(Query(q)) => q,
        Err(err) => {
            return ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_QUERY_PARAM",
                err.body_text(),
            )
            .into_response();
        }
    };
    match list_categories_workflow(&*state.category_repo, &claims, params).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /categories` — creates a custom family category (`Permission::RecordAnyTransaction`).
pub async fn post_categories<C, T, M, E, P>(
    State(state): State<AppState<C, T, M, E, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateCategoryRequest>,
) -> Response
where
    C: CategoryRepository + Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    match create_category_workflow(&*state.category_repo, &claims, req).await {
        Ok(resp) => created(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /categories/{id}` — updates mutable metadata on an active custom category.
pub async fn put_category<C, T, M, E, P>(
    State(state): State<AppState<C, T, M, E, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<UpdateCategoryRequest>,
) -> Response
where
    C: CategoryRepository + Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let category_id = match parse_path_category_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match update_category_workflow(&state, &claims, category_id, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `DELETE /categories/{id}` — soft-deletes an active custom category.
pub async fn delete_category<C, T, M, E, P>(
    State(state): State<AppState<C, T, M, E, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    C: CategoryRepository + Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let category_id = match parse_path_category_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match delete_category_workflow(&state, &claims, category_id).await {
        Ok(()) => no_content().into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn list_categories_workflow<C: CategoryRepository>(
    repo: &C,
    claims: &AuthClaims,
    query: ListCategoriesQuery,
) -> Result<ListCategoriesResponse, DomainError> {
    let categories = repo
        .list_for_family(claims.family_id, query.kind, query.include_deleted)
        .await?;
    let items = categories.iter().map(CategoryResponse::from).collect();
    Ok(ListCategoriesResponse { items })
}

async fn create_category_workflow<C: CategoryRepository>(
    repo: &C,
    claims: &AuthClaims,
    req: CreateCategoryRequest,
) -> Result<CategoryResponse, DomainError> {
    let params = build_create_params(claims, req)?;
    let category = Category::create_custom(params)?;
    repo.insert_new(&category).await?;
    Ok(CategoryResponse::from(&category))
}

async fn update_category_workflow<C, T, M, E, P>(
    state: &AppState<C, T, M, E, P>,
    claims: &AuthClaims,
    category_id: CategoryId,
    req: UpdateCategoryRequest,
) -> Result<CategoryResponse, DomainError>
where
    C: CategoryRepository,
    P: EventPublisher,
{
    let fields = parse_update_fields(req)?;
    let updated = state
        .category_repo
        .update(claims.family_id, category_id, |category| {
            apply_category_update(category, claims, &fields)
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    Ok(updated.value)
}

async fn delete_category_workflow<C, T, M, E, P>(
    state: &AppState<C, T, M, E, P>,
    claims: &AuthClaims,
    category_id: CategoryId,
) -> Result<(), DomainError>
where
    C: CategoryRepository,
    P: EventPublisher,
{
    let updated = state
        .category_repo
        .update(claims.family_id, category_id, |category| {
            let events = category.soft_delete(claims.role, &claims.permissions)?;
            Ok(((), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    Ok(())
}

fn build_create_params(
    claims: &AuthClaims,
    req: CreateCategoryRequest,
) -> Result<CreateCategoryParams, DomainError> {
    Ok(CreateCategoryParams {
        family_id: claims.family_id,
        caller_role: claims.role,
        caller_permissions: claims.permissions.clone(),
        name: CategoryName::try_new(req.name)?,
        kind: req.kind,
        icon: req.icon.map(CategoryIcon::try_new).transpose()?,
        color: req.color.map(HexColor::try_new).transpose()?,
    })
}

fn parse_update_fields(req: UpdateCategoryRequest) -> Result<ParsedCategoryUpdate, DomainError> {
    Ok(ParsedCategoryUpdate {
        name: CategoryName::try_new(req.name)?,
        icon: req.icon.map(CategoryIcon::try_new).transpose()?,
        color: req.color.map(HexColor::try_new).transpose()?,
    })
}

fn apply_category_update(
    category: &mut Category,
    claims: &AuthClaims,
    fields: &ParsedCategoryUpdate,
) -> Result<(CategoryResponse, Vec<DomainEvent>), DomainError> {
    // Cloned per attempt because OCC retries may re-execute this closure.
    let params = UpdateCategoryParams {
        caller_role: claims.role,
        caller_permissions: claims.permissions.clone(),
        name: fields.name.clone(),
        icon: fields.icon.clone(),
        color: fields.color.clone(),
    };
    let events = category.update(params)?;
    Ok((CategoryResponse::from(&*category), events))
}
