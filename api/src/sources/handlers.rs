use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use uuid::Uuid;

use super::models::Source;
use super::repository;
use crate::auth::AuthExtractor;
use crate::common::{PaginatedResponse, Pagination};
use crate::error::AppError;
use crate::state::AppState;

use crate::memories;

async fn list_sources(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Query(pagination): Query<Pagination>,
) -> Result<Json<PaginatedResponse<Source>>, AppError> {
    // A Source is the raw text its memories were extracted from, so it is
    // gated on their realms — see `sources::repository::source_realm_gate`.
    let realms = memories::CallerRealms::from_claims(&claims)?;
    let (sources, total) = repository::list(
        state.pool(),
        pagination.limit(),
        pagination.offset(),
        &realms.read,
    )
    .await?;
    Ok(Json(PaginatedResponse::new(
        sources,
        Some(total),
        &pagination,
    )))
}

async fn get_source(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Path(id): Path<Uuid>,
) -> Result<Json<SourceWithMemories>, AppError> {
    let realms = memories::CallerRealms::from_claims(&claims)?;
    let source = repository::get_by_id(state.pool(), id, &realms.read).await?;

    // The linked memories used to be fetched with a SELECT spelled out here,
    // which is precisely the shape the store seam exists to prevent: a read of
    // Memory data that never confronted the Realm predicate.
    let linked = memories::MemoryStore::for_realms(&state, realms)
        .list_for_source(id)
        .await?;

    Ok(Json(SourceWithMemories {
        source,
        memories: linked,
    }))
}

#[derive(serde::Serialize)]
struct SourceWithMemories {
    #[serde(flatten)]
    source: Source,
    memories: Vec<memories::Memory>,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/sources", get(list_sources))
        .route("/sources/{id}", get(get_source))
}
