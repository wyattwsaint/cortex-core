use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use uuid::Uuid;

use super::{models::*, repository};
use crate::auth::AuthExtractor;
use crate::error::AppError;
use crate::state::AppState;

async fn create_context(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
    Json(req): Json<CreateContext>,
) -> Result<(axum::http::StatusCode, Json<Context>), AppError> {
    if req.name.trim().is_empty() {
        return Err(AppError::BadRequest("Name cannot be empty".to_string()));
    }
    let ctx = repository::create(state.pool(), &req).await?;
    Ok((axum::http::StatusCode::CREATED, Json(ctx)))
}

async fn get_context(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<Json<Context>, AppError> {
    let ctx = repository::get_by_id(state.pool(), id).await?;
    Ok(Json(ctx))
}

async fn list_contexts(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
) -> Result<Json<Vec<Context>>, AppError> {
    let contexts = repository::list(state.pool()).await?;
    Ok(Json(contexts))
}

async fn update_context(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateContext>,
) -> Result<Json<Context>, AppError> {
    let ctx = repository::update(state.pool(), id, &req).await?;
    Ok(Json(ctx))
}

async fn delete_context(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<axum::http::StatusCode, AppError> {
    repository::soft_delete(state.pool(), id).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/contexts", post(create_context).get(list_contexts))
        .route(
            "/contexts/{id}",
            get(get_context).put(update_context).delete(delete_context),
        )
}
