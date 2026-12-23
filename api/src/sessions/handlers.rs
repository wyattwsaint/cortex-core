use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use uuid::Uuid;

use super::{models::*, repository};
use crate::auth::AuthExtractor;
use crate::error::AppError;
use crate::state::AppState;

async fn create_session(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
    Json(req): Json<CreateSession>,
) -> Result<(axum::http::StatusCode, Json<Session>), AppError> {
    if req.platform.trim().is_empty() {
        return Err(AppError::BadRequest("Platform cannot be empty".to_string()));
    }
    let session = repository::create(state.pool(), &req).await?;
    Ok((axum::http::StatusCode::CREATED, Json(session)))
}

async fn get_session(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<Json<Session>, AppError> {
    let session = repository::get_by_id(state.pool(), id).await?;
    Ok(Json(session))
}

async fn list_sessions(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
) -> Result<Json<Vec<Session>>, AppError> {
    let sessions = repository::list(state.pool()).await?;
    Ok(Json(sessions))
}

async fn end_session(
    State(state): State<AppState>,
    AuthExtractor(_): AuthExtractor,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateSession>,
) -> Result<Json<Session>, AppError> {
    let session = repository::end_session(state.pool(), id, req.metadata).await?;
    Ok(Json(session))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/sessions", post(create_session).get(list_sessions))
        .route("/sessions/{id}", get(get_session).put(end_session))
}
