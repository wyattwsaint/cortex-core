use serde::{Deserialize, Serialize};
use sqlx::types::JsonValue;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::realm::Realm;

/// Memory types
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::Type, PartialEq)]
#[sqlx(type_name = "memory_type", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum MemoryType {
    Decision,
    Preference,
    Fact,
    Observation,
    Pattern,
    Thought,
    Procedure,
    Correction,
}

/// Full memory as stored in DB
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Memory {
    pub id: Uuid,
    pub content: String,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub memory_type: MemoryType,
    pub tags: Vec<String>,
    pub confidence: f64,
    /// The memory's disclosure scope. Nullable: rows written before Realm
    /// existed carry none, and nothing filters on it yet.
    ///
    /// Deliberately absent from `CreateMemory`, `UpdateMemory` and
    /// `SupersedeMemory` — a realm is stamped from the caller's credential and
    /// can never be supplied, or widened, by a request body.
    pub realm: Option<Realm>,
    pub source: Option<String>,
    pub source_id: Option<Uuid>,
    pub context_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub metadata: Option<JsonValue>,
    pub superseded_by: Option<Uuid>,
    pub version: i32,
    pub is_active: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub observed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// Create a new memory
#[derive(Debug, Deserialize)]
pub struct CreateMemory {
    pub content: String,
    #[serde(rename = "type")]
    pub memory_type: Option<MemoryType>,
    pub tags: Option<Vec<String>>,
    pub confidence: Option<f64>,
    pub source: Option<String>,
    pub source_id: Option<Uuid>,
    pub context_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub metadata: Option<JsonValue>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub observed_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
}

/// Update an existing memory
#[derive(Debug, Deserialize)]
pub struct UpdateMemory {
    pub content: Option<String>,
    #[serde(rename = "type")]
    pub memory_type: Option<MemoryType>,
    pub tags: Option<Vec<String>>,
    pub confidence: Option<f64>,
    pub source: Option<String>,
    pub context_id: Option<Uuid>,
    pub metadata: Option<JsonValue>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
}

/// Filter parameters for listing memories
#[derive(Debug, Deserialize)]
pub struct MemoryFilter {
    #[serde(rename = "type")]
    pub memory_type: Option<MemoryType>,
    pub tag: Option<String>,
    pub source: Option<String>,
    pub context_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub is_active: Option<bool>,
    /// If true, only return memories where embedding IS NULL (for re-embedding backlog).
    pub missing_embedding: Option<bool>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
    /// If true, skip the COUNT(*) query and return `total: null`. Used by
    /// callers (paginated workers, ad-hoc scripts) that walk the listing without
    /// consuming `total` — saves an O(N) scan per call. Default false to keep
    /// legacy callers' pagination metadata intact.
    pub skip_count: Option<bool>,
}

impl MemoryFilter {
    /// True when the caller asked for nothing in particular — the bare,
    /// recency-ordered read that unprompted recall is made of.
    ///
    /// Any filter at all makes the listing a question the caller actually
    /// asked, and the answer must not be quietly incomplete. That matters
    /// beyond politeness: the background workers select the memories they have
    /// work to do on by tag (`embed:pending`, the enrichment states) and by
    /// `missing_embedding`, so a filtered listing that withheld rows would
    /// leave those rows permanently unembedded, and therefore missing from the
    /// semantic arm of search.
    ///
    /// Pagination, `is_active` and `skip_count` do not count — they shape the
    /// page, not which memories are eligible for it.
    pub fn is_unfiltered(&self) -> bool {
        self.memory_type.is_none()
            && self.tag.is_none()
            && self.source.is_none()
            && self.context_id.is_none()
            && self.session_id.is_none()
            && self.missing_embedding != Some(true)
    }
}

/// Request to supersede a memory
#[derive(Debug, Deserialize)]
pub struct SupersedeMemory {
    pub content: String,
    #[serde(rename = "type")]
    pub memory_type: Option<MemoryType>,
    pub tags: Option<Vec<String>>,
    pub confidence: Option<f64>,
    pub metadata: Option<JsonValue>,
}
