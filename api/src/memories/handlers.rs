use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use uuid::Uuid;

use super::models::*;
use super::store::MemoryStore;
use crate::auth::AuthExtractor;
use crate::common::{PaginatedResponse, Pagination};
use crate::error::AppError;
use crate::state::AppState;

async fn create_memory(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Json(req): Json<CreateMemory>,
) -> Result<(axum::http::StatusCode, Json<Memory>), AppError> {
    if req.content.trim().is_empty() {
        return Err(AppError::BadRequest("Content cannot be empty".to_string()));
    }

    let memory = MemoryStore::for_caller(&state, &claims)?
        .create(req)
        .await?;
    Ok((axum::http::StatusCode::CREATED, Json(memory)))
}

async fn get_memory(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<Json<Memory>, AppError> {
    let memory = MemoryStore::for_caller(&state, &claims)?.get(id).await?;
    Ok(Json(memory))
}

async fn list_memories(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Query(filter): Query<MemoryFilter>,
) -> Result<Json<PaginatedResponse<Memory>>, AppError> {
    let pagination = Pagination {
        page: filter.page,
        per_page: filter.per_page,
    };
    let (memories, total) = MemoryStore::for_caller(&state, &claims)?
        .list(&filter)
        .await?;
    Ok(Json(PaginatedResponse::new(memories, total, &pagination)))
}

/// How many memories unprompted recall returns. Same default and same clamp as
/// a listing page, so nothing about the volume is a surprise; there is no page
/// number, because a push has no second page.
#[derive(Debug, Deserialize)]
struct RecallQuery {
    limit: Option<i64>,
}

impl RecallQuery {
    fn limit(&self) -> i64 {
        self.limit.unwrap_or(20).clamp(1, 100)
    }
}

/// GET /memories/authored — unprompted recall.
///
/// The read the SessionStart hook performs: the newest *authored* memories,
/// filtered to the caller's Realms and never Sequestered. A separate route from
/// `GET /memories` rather than a parameter on it, so that no combination of
/// query parameters can turn a listing into this and no parameter on this can
/// widen it back into a listing. `limit` is the only input it takes.
///
/// Answers a bare JSON array. There is no `total` and no pagination: this is a
/// fixed-size push, not a page of something larger.
async fn authored_memories(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Query(query): Query<RecallQuery>,
) -> Result<Json<Vec<Memory>>, AppError> {
    let memories = MemoryStore::for_caller(&state, &claims)?
        .unprompted_recall(query.limit())
        .await?;
    Ok(Json(memories))
}

async fn update_memory(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateMemory>,
) -> Result<Json<Memory>, AppError> {
    let memory = MemoryStore::for_caller(&state, &claims)?
        .update(id, req)
        .await?;
    Ok(Json(memory))
}

async fn delete_memory(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<axum::http::StatusCode, AppError> {
    MemoryStore::for_caller(&state, &claims)?.delete(id).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn supersede_memory(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Path(id): Path<Uuid>,
    Json(req): Json<SupersedeMemory>,
) -> Result<(axum::http::StatusCode, Json<Memory>), AppError> {
    if req.content.trim().is_empty() {
        return Err(AppError::BadRequest("Content cannot be empty".to_string()));
    }

    let memory = MemoryStore::for_caller(&state, &claims)?
        .supersede(id, req)
        .await?;
    Ok((axum::http::StatusCode::CREATED, Json(memory)))
}

async fn memory_history(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<Memory>>, AppError> {
    let history = MemoryStore::for_caller(&state, &claims)?
        .history(id)
        .await?;
    Ok(Json(history))
}

/// POST /memories/:id/reembed — regenerate the embedding for an existing memory
/// using its current content. On success, the `embed:pending` tag is stripped.
/// Used by the enrichment worker to retry memories whose inline embed call
/// failed at insert time.
async fn reembed_memory(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<Json<Memory>, AppError> {
    let memory = MemoryStore::for_caller(&state, &claims)?
        .reembed(id)
        .await?;
    Ok(Json(memory))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/memories", post(create_memory).get(list_memories))
        // Ahead of `/memories/{id}` in the source, though the router does not
        // need it to be: a static segment outranks a dynamic one in axum's
        // matcher, so `authored` is never mistaken for an id.
        .route("/memories/authored", get(authored_memories))
        .route(
            "/memories/{id}",
            get(get_memory).put(update_memory).delete(delete_memory),
        )
        .route("/memories/{id}/supersede", post(supersede_memory))
        .route("/memories/{id}/history", get(memory_history))
        .route("/memories/{id}/reembed", post(reembed_memory))
}
