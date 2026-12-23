use serde::{Deserialize, Serialize};
use sqlx::types::JsonValue;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::Type, PartialEq)]
#[sqlx(type_name = "source_type", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum SourceType {
    Transcript,
    Article,
    Document,
    Conversation,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Source {
    pub id: Uuid,
    pub content: String,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub source_type: SourceType,
    pub origin: Option<String>,
    pub media_url: Option<String>,
    pub duration_seconds: Option<i32>,
    pub metadata: Option<JsonValue>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Deserialize)]
pub struct CreateSource {
    pub content: String,
    #[serde(rename = "type")]
    pub source_type: SourceType,
    pub origin: Option<String>,
    pub media_url: Option<String>,
    pub duration_seconds: Option<i32>,
    pub metadata: Option<JsonValue>,
}
