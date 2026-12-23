use sqlx::PgPool;
use uuid::Uuid;

use super::models::*;
use crate::error::AppError;

pub async fn create(pool: &PgPool, req: &CreateSession) -> Result<Session, AppError> {
    let id = Uuid::new_v4();
    let row = sqlx::query_as::<_, Session>(
        r#"
        INSERT INTO sessions (id, platform, context_id, metadata)
        VALUES ($1, $2, $3, $4)
        RETURNING id, platform, context_id, metadata, started_at, ended_at, created_at
        "#,
    )
    .bind(id)
    .bind(&req.platform)
    .bind(req.context_id)
    .bind(&req.metadata)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> Result<Session, AppError> {
    sqlx::query_as::<_, Session>(
        "SELECT id, platform, context_id, metadata, started_at, ended_at, created_at FROM sessions WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Session {id} not found")))
}

pub async fn list(pool: &PgPool) -> Result<Vec<Session>, AppError> {
    let rows = sqlx::query_as::<_, Session>(
        "SELECT id, platform, context_id, metadata, started_at, ended_at, created_at FROM sessions ORDER BY started_at DESC LIMIT 50",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn end_session(
    pool: &PgPool,
    id: Uuid,
    metadata: Option<serde_json::Value>,
) -> Result<Session, AppError> {
    let row = sqlx::query_as::<_, Session>(
        r#"
        UPDATE sessions SET ended_at = NOW(), metadata = COALESCE($2, metadata)
        WHERE id = $1 AND ended_at IS NULL
        RETURNING id, platform, context_id, metadata, started_at, ended_at, created_at
        "#,
    )
    .bind(id)
    .bind(&metadata)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound("Session not found or already ended".to_string()))?;
    Ok(row)
}
