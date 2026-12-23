use std::time::Instant;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use pgvector::Vector;
use time::OffsetDateTime;

use super::models::*;
use crate::auth::AuthExtractor;
use crate::error::AppError;
use crate::memories::{CallerRealms, MemoryStore, MemoryType};
use crate::state::AppState;

/// Over-fetch factor: how many candidates to pull from SQL relative to `limit`,
/// so the Rust-side dedup pass has room to drop near-duplicates and still
/// return `limit` rows.
const OVERFETCH_FACTOR: i64 = 3;

/// Cosine-similarity threshold above which two results are treated as
/// near-duplicates. Nomic embeddings cluster broad "same-topic" pairs even
/// past 0.94 (e.g. five different plugin preferences all land near each
/// other). 0.985 is strict enough that only true near-identical content —
/// re-ingested emails, re-pasted notes, reworded duplicates — gets dropped.
const DEDUP_COSINE_THRESHOLD: f64 = 0.985;

/// Magnitude of the additive recency bonus for volatile memory types.
/// Tie-break only: small enough to never bury a uniquely-strong old match.
const RECENCY_BONUS: f64 = 0.005;

/// Half-life for the recency decay exponent. A 60-day-old volatile memory
/// receives half the bonus of a brand-new one.
const RECENCY_HALF_LIFE_DAYS: f64 = 60.0;

fn is_durable_type(t: &MemoryType) -> bool {
    matches!(
        t,
        MemoryType::Fact | MemoryType::Decision | MemoryType::Procedure
    )
}

fn recency_bonus(memory_type: &MemoryType, created_at: OffsetDateTime) -> f64 {
    if is_durable_type(memory_type) {
        return 0.0;
    }
    let age_seconds = (OffsetDateTime::now_utc() - created_at)
        .whole_seconds()
        .max(0) as f64;
    let age_days = age_seconds / 86_400.0;
    RECENCY_BONUS * (-age_days / RECENCY_HALF_LIFE_DAYS).exp()
}

/// Cosine similarity between two vectors. Assumes equal dimension (nomic-embed
/// always returns 768); short-circuits if either vector is zero.
fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for i in 0..a.len() {
        let x = a[i] as f64;
        let y = b[i] as f64;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 {
        0.0
    } else {
        dot / denom
    }
}

/// Drop near-duplicates in place, preferring higher-scoring rows.
fn dedup_in_place(results: &mut Vec<SearchResult>) {
    let mut i = 0;
    while i < results.len() {
        let mut j = i + 1;
        while j < results.len() {
            let drop = match (&results[i].embedding, &results[j].embedding) {
                (Some(a), Some(b)) => cosine(a.as_slice(), b.as_slice()) > DEDUP_COSINE_THRESHOLD,
                _ => false,
            };
            if drop {
                results.remove(j);
            } else {
                j += 1;
            }
        }
        i += 1;
    }
}

async fn search(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Json(req): Json<SearchRequest>,
) -> Result<Json<Vec<SearchResult>>, AppError> {
    if req.query.trim().is_empty() {
        return Err(AppError::BadRequest("Query cannot be empty".to_string()));
    }

    // Established before anything expensive happens: a credential that may not
    // read is refused without first paying an embedding round-trip.
    let realms = CallerRealms::from_claims(&claims)?;

    let limit = req.limit.unwrap_or(10).clamp(1, 50);
    let semantic_weight = req.semantic_weight.unwrap_or(0.7).clamp(0.0, 1.0);
    let text_weight = 1.0 - semantic_weight;
    let rrf_k = req.rrf_k.unwrap_or(60.0).max(1.0);
    let rerank = req.rerank.unwrap_or(true);

    // Over-fetch when reranking so dedup has headroom.
    let sql_limit = if rerank {
        limit * OVERFETCH_FACTOR
    } else {
        limit
    };

    let handler_start = Instant::now();

    // The fulltext-only arm never touches the semantic index, so skip the Ollama
    // embed round-trip for it. Hybrid and vector both need the query vector.
    let mut embed_ms = 0.0;
    let embedding_vec = if matches!(req.mode, SearchMode::Fulltext) {
        None
    } else {
        let embed_start = Instant::now();
        let embedding = state.embedding_client().embed(&req.query).await?;
        embed_ms = embed_start.elapsed().as_secs_f64() * 1000.0;
        Some(Vector::from(embedding))
    };

    // Gate which retrieval arm(s) actually run. `semantic_weight = 0` does NOT
    // isolate an arm (the fused FULL OUTER JOIN still admits zero-weighted rows),
    // so single-arm modes use dedicated queries rather than faked weights.
    let sql_start = Instant::now();
    let mut results = MemoryStore::for_realms(&state, realms)
        .search(&SearchQuery {
            mode: req.mode,
            query: req.query,
            embedding: embedding_vec,
            limit: sql_limit,
            memory_type: req.memory_type,
            context_id: req.context_id,
            tag: req.tag,
            semantic_weight,
            text_weight,
            rrf_k,
        })
        .await?;
    let sql_ms = sql_start.elapsed().as_secs_f64() * 1000.0;
    let sql_rows = results.len();

    let rerank_start = Instant::now();
    if rerank {
        // Confidence gate + additive recency bonus.
        for r in results.iter_mut() {
            let confidence_factor = 0.5 + 0.5 * r.confidence;
            r.score = r.score * confidence_factor + recency_bonus(&r.memory_type, r.created_at);
        }
        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        dedup_in_place(&mut results);
        results.truncate(limit as usize);
    }
    let rerank_ms = rerank_start.elapsed().as_secs_f64() * 1000.0;

    tracing::info!(
        target: "cortex_api::perf",
        phase = "search",
        embed_ms = embed_ms,
        sql_ms = sql_ms,
        sql_rows = sql_rows,
        rerank_ms = rerank_ms,
        rerank_enabled = rerank,
        final_rows = results.len(),
        handler_ms = handler_start.elapsed().as_secs_f64() * 1000.0,
    );

    // Strip embeddings from the response.
    for r in results.iter_mut() {
        r.embedding = None;
    }

    Ok(Json(results))
}

pub fn router() -> Router<AppState> {
    Router::new().route("/search", post(search))
}
