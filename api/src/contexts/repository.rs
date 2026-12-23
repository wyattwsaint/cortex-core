use sqlx::PgPool;
use uuid::Uuid;

use super::models::*;
use crate::error::AppError;

pub async fn create(pool: &PgPool, req: &CreateContext) -> Result<Context, AppError> {
    let id = Uuid::new_v4();
    let row = sqlx::query_as::<_, Context>(
        r#"
        INSERT INTO contexts (id, name, description, parent_id, metadata)
        VALUES ($1, $2, $3, $4, $5)
        RETURNING id, name, description, parent_id, metadata, is_active, created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(&req.name)
    .bind(&req.description)
    .bind(req.parent_id)
    .bind(&req.metadata)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> Result<Context, AppError> {
    sqlx::query_as::<_, Context>(
        "SELECT id, name, description, parent_id, metadata, is_active, created_at, updated_at FROM contexts WHERE id = $1 AND is_active = true",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Context {id} not found")))
}

pub async fn list(pool: &PgPool) -> Result<Vec<Context>, AppError> {
    let rows = sqlx::query_as::<_, Context>(
        "SELECT id, name, description, parent_id, metadata, is_active, created_at, updated_at FROM contexts WHERE is_active = true ORDER BY name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn update(pool: &PgPool, id: Uuid, req: &UpdateContext) -> Result<Context, AppError> {
    let current = get_by_id(pool, id).await?;
    let name = req.name.as_deref().unwrap_or(&current.name);
    let description = req.description.clone().or(current.description);
    let parent_id = req.parent_id.or(current.parent_id);
    let metadata = req.metadata.clone().or(current.metadata);

    let row = sqlx::query_as::<_, Context>(
        r#"
        UPDATE contexts SET name = $2, description = $3, parent_id = $4, metadata = $5, updated_at = NOW()
        WHERE id = $1
        RETURNING id, name, description, parent_id, metadata, is_active, created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(&description)
    .bind(parent_id)
    .bind(&metadata)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

pub async fn soft_delete(pool: &PgPool, id: Uuid) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE contexts SET is_active = false, updated_at = NOW() WHERE id = $1 AND is_active = true",
    )
    .bind(id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Context {id} not found")));
    }
    Ok(())
}
