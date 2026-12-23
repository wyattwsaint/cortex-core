use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::memories::MemoryType;

/// Which retrieval arm(s) to run.
///
/// `Hybrid` fuses both arms with RRF (the production default). `Vector` and
/// `Fulltext` isolate a single arm so retrieval quality can be ablated arm vs.
/// fused. Note `semantic_weight = 0` does NOT isolate an arm — the fused FULL
/// OUTER JOIN still admits zero-weighted rows — so the arm gating lives here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    /// RRF fusion of the semantic and fulltext arms. Default.
    #[default]
    Hybrid,
    /// Semantic arm only: rank by pgvector cosine distance.
    Vector,
    /// Fulltext arm only: rank by Postgres `websearch_to_tsquery` ts_rank.
    Fulltext,
}

#[derive(Debug, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    pub limit: Option<i64>,
    pub memory_type: Option<MemoryType>,
    pub context_id: Option<Uuid>,
    pub tag: Option<String>,
    /// Retrieval mode: `hybrid` (default), `vector`, or `fulltext`.
    #[serde(default)]
    pub mode: SearchMode,
    /// Weight for semantic search (0.0-1.0). Default 0.7. Only used in `hybrid`.
    pub semantic_weight: Option<f64>,
    /// RRF dampening constant. Larger = flatter contribution across ranks. Default 60.
    pub rrf_k: Option<f64>,
    /// If false, skip confidence gate, recency bonus, and near-duplicate dedup.
    /// Default true.
    pub rerank: Option<bool>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SearchResult {
    pub id: Uuid,
    pub content: String,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub memory_type: MemoryType,
    pub tags: Vec<String>,
    pub confidence: f64,
    pub source: Option<String>,
    pub score: f64,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Only populated for rerank path; stripped before JSON response.
    #[serde(skip)]
    pub embedding: Option<pgvector::Vector>,
}

/// The retrieval parameters the store seam needs, with every default already
/// resolved by the handler. Separate from [`SearchRequest`] so that the store
/// takes validated values rather than raw `Option`s off the wire — and so that
/// a later Realm predicate is added here rather than to a request body.
#[derive(Debug)]
pub struct SearchQuery {
    pub mode: SearchMode,
    pub query: String,
    /// The embedded query. `None` only in `Fulltext` mode, which never touches
    /// the semantic index.
    pub embedding: Option<pgvector::Vector>,
    /// Row cap for the SQL, already scaled by the handler's over-fetch factor.
    pub limit: i64,
    pub memory_type: Option<MemoryType>,
    pub context_id: Option<Uuid>,
    pub tag: Option<String>,
    pub semantic_weight: f64,
    pub text_weight: f64,
    pub rrf_k: f64,
}
