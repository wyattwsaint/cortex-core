use axum::extract::{Multipart, State};
use axum::routing::post;
use axum::{Json, Router};
use uuid::Uuid;

use super::models::*;
use crate::auth::AuthExtractor;
use crate::error::AppError;
use crate::memories::models::{CreateMemory, MemoryType};
use crate::memories::{CallerRealms, MemoryStore};
use crate::sources::models::CreateSource;
use crate::sources::repository as source_repo;
use crate::state::AppState;

/// POST /ingest/audio — accepts multipart audio upload.
/// Audio transcription happens in the Python bot service.
async fn ingest_audio(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    mut multipart: Multipart,
) -> Result<Json<IngestJob>, AppError> {
    // Before a byte of the upload is read: this door writes a Source, and a
    // credential that may not write must not reach the table through it just
    // because the memories are made later, elsewhere.
    CallerRealms::from_claims(&claims)?.writing()?;

    let job_id = Uuid::new_v4();
    let mut audio_data: Option<Vec<u8>> = None;
    let mut filename: Option<String> = None;
    let mut context_id: Option<Uuid> = None;
    let mut origin: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "file" => {
                filename = field.file_name().map(|s| s.to_string());
                audio_data = Some(
                    field
                        .bytes()
                        .await
                        .map_err(|e| AppError::BadRequest(e.to_string()))?
                        .to_vec(),
                );
            }
            "context_id" => {
                let text = field.text().await.unwrap_or_default();
                context_id = Uuid::parse_str(&text).ok();
            }
            "origin" => {
                origin = Some(field.text().await.unwrap_or_default());
            }
            _ => {}
        }
    }

    let _audio_data =
        audio_data.ok_or_else(|| AppError::BadRequest("No audio file provided".to_string()))?;

    let source = source_repo::create(
        state.pool(),
        &CreateSource {
            content: format!(
                "[Audio pending transcription: {}]",
                filename.as_deref().unwrap_or("unknown")
            ),
            source_type: crate::sources::models::SourceType::Transcript,
            origin: origin.or(Some("audio_upload".to_string())),
            media_url: None,
            duration_seconds: None,
            metadata: Some(serde_json::json!({
                "job_id": job_id.to_string(),
                "filename": filename,
                "status": "queued",
                "context_id": context_id,
            })),
        },
    )
    .await?;

    Ok(Json(IngestJob {
        job_id,
        status: IngestStatus::Queued,
        source_id: Some(source.id),
        memories_created: None,
        message: "Audio queued for transcription. The bot service will process it.".to_string(),
    }))
}

/// POST /ingest/text — accepts long text, queues LLM parsing for background
/// processing. The request returns as soon as the raw source row is persisted;
/// parsing and per-memory inserts happen in a spawned task so the caller never
/// waits on Ollama.
async fn ingest_text(
    State(state): State<AppState>,
    AuthExtractor(claims): AuthExtractor,
    Json(req): Json<IngestTextRequest>,
) -> Result<Json<IngestJob>, AppError> {
    if req.content.trim().is_empty() {
        return Err(AppError::BadRequest("Content cannot be empty".to_string()));
    }

    // Established on the request path, where the credential still exists, and
    // carried into the spawned task: a credential that cannot write is refused
    // here rather than in a background task nobody is waiting on, where the
    // failure would be a warning in a log and a memory that never appeared.
    let realms = CallerRealms::from_claims(&claims)?;
    realms.writing()?;

    let job_id = Uuid::new_v4();

    let source = source_repo::create(
        state.pool(),
        &CreateSource {
            content: req.content.clone(),
            source_type: crate::sources::models::SourceType::Document,
            origin: req.origin.clone(),
            media_url: None,
            duration_seconds: None,
            metadata: Some(serde_json::json!({
                "job_id": job_id.to_string(),
                "ingested_by": claims.name,
                "status": "queued",
            })),
        },
    )
    .await?;

    let source_id = source.id;
    // By the time the parsed memories are inserted the request — and its
    // claims — are long gone, but the memories are still the caller's.
    tokio::spawn(process_ingest_text(state.clone(), req, source_id, realms));

    Ok(Json(IngestJob {
        job_id,
        status: IngestStatus::Queued,
        source_id: Some(source_id),
        memories_created: None,
        message: "Queued for ingest. Memories will appear in search within a few seconds."
            .to_string(),
    }))
}

/// Background task: parse the source text via Ollama and persist each extracted
/// memory. Each insert uses the instant-store pattern (insert with
/// `embed:pending`, then `spawn_embed_backfill`), so search availability
/// follows the same rules as direct POST /memories.
///
/// CRITICAL: when the LLM returns `[]` or errors, fall back to storing the raw
/// content as a single `thought`. This is the 2026-04-22 fix —
/// without it, markdown-heavy inputs silently lose their data into source-only
/// rows. Moving this logic from the request path into the spawned task does
/// not change the invariant: every /ingest/text call must produce at least one
/// memory row tied to the source.
async fn process_ingest_text(
    state: AppState,
    req: IngestTextRequest,
    source_id: Uuid,
    realms: CallerRealms,
) {
    let parsed = parse_text_with_ollama(state.config(), &req.content)
        .await
        .and_then(|items| {
            if items.is_empty() {
                Err(AppError::Internal(
                    "LLM returned empty memory list".to_string(),
                ))
            } else {
                Ok(items)
            }
        });

    match parsed {
        Ok(items) => {
            let count = items.len();
            for item in items {
                insert_parsed_memory(&state, &req, source_id, item, realms.clone()).await;
            }
            tracing::info!("Ingest source {source_id} parsed into {count} memories");
        }
        Err(e) => {
            tracing::warn!(
                "Ollama parsing failed for source {source_id}, storing as single thought: {e}"
            );
            insert_fallback_thought(&state, &req, source_id, e, realms).await;
        }
    }
}

async fn insert_parsed_memory(
    state: &AppState,
    req: &IngestTextRequest,
    source_id: Uuid,
    item: ParsedMemory,
    realms: CallerRealms,
) {
    let create = CreateMemory {
        content: item.content,
        memory_type: Some(item.memory_type),
        tags: Some(item.tags),
        confidence: Some(item.confidence),
        source: req.origin.clone(),
        source_id: Some(source_id),
        context_id: req.context_id,
        session_id: None,
        metadata: None,
        observed_at: None,
        expires_at: None,
    };
    if let Err(e) = MemoryStore::for_realms(state, realms).create(create).await {
        tracing::warn!("Ingest memory insert failed for source {source_id}: {e}");
    }
}

async fn insert_fallback_thought(
    state: &AppState,
    req: &IngestTextRequest,
    source_id: Uuid,
    parse_err: AppError,
    realms: CallerRealms,
) {
    let create = CreateMemory {
        content: req.content.clone(),
        memory_type: Some(MemoryType::Thought),
        tags: None,
        confidence: Some(0.6),
        source: req.origin.clone(),
        source_id: Some(source_id),
        context_id: req.context_id,
        session_id: None,
        metadata: Some(serde_json::json!({"parse_error": parse_err.to_string()})),
        observed_at: None,
        expires_at: None,
    };
    if let Err(e) = MemoryStore::for_realms(state, realms).create(create).await {
        tracing::warn!("Fallback thought insert failed for source {source_id}: {e}");
    }
}

#[derive(Debug, serde::Deserialize)]
struct ParsedMemory {
    content: String,
    #[serde(rename = "type", deserialize_with = "deserialize_memory_type_lenient")]
    memory_type: MemoryType,
    tags: Vec<String>,
    confidence: f64,
}

/// Deserialize `type` leniently: accept any case, and coerce unknown variants
/// to `Thought` (the catch-all) instead of failing the whole array.
///
/// Why: LLMs occasionally invent type names outside the prompt's allow-list
/// (e.g. "knowledge", "insight", "summary"). Strict deserialization meant one
/// stray item killed the entire parse, dropping every other extracted memory
/// into a single fallback thought — losing the structured data.
fn deserialize_memory_type_lenient<'de, D>(deserializer: D) -> Result<MemoryType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    let raw = String::deserialize(deserializer)?;
    Ok(match raw.trim().to_ascii_lowercase().as_str() {
        "decision" => MemoryType::Decision,
        "preference" => MemoryType::Preference,
        "fact" => MemoryType::Fact,
        "observation" => MemoryType::Observation,
        "pattern" => MemoryType::Pattern,
        "thought" => MemoryType::Thought,
        "procedure" => MemoryType::Procedure,
        "correction" => MemoryType::Correction,
        _ => MemoryType::Thought,
    })
}

async fn parse_text_with_ollama(
    config: &crate::config::Config,
    text: &str,
) -> Result<Vec<ParsedMemory>, AppError> {
    let prompt = format!(
        r#"Extract structured memories from the following text. For each distinct piece of information, provide:
- content: the memory text (concise, self-contained)
- type: one of "decision", "preference", "fact", "observation", "pattern", "thought", "procedure", "correction"
- tags: relevant tags as an array of strings
- confidence: 0.0-1.0 how confident you are this is accurate

Respond ONLY with a JSON array of objects. No markdown, no explanation.

Text:
{text}"#
    );

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/api/generate", config.ollama_url))
        .json(&serde_json::json!({
            "model": config.ollama_llm_model,
            "prompt": prompt,
            "stream": false,
            "format": "json",
        }))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Ollama request failed: {e}")))?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Internal(format!("Ollama error: {body}")));
    }

    #[derive(serde::Deserialize)]
    struct OllamaResponse {
        response: String,
    }

    let ollama_resp: OllamaResponse = resp
        .json()
        .await
        .map_err(|e| AppError::Internal(format!("Ollama parse error: {e}")))?;

    parse_memories_json(&ollama_resp.response)
}

/// Pure, testable JSON-shape adapter for Ollama LLM output.
///
/// LLMs are inconsistent about response shape even with `format: "json"`,
/// so we accept three forms in order of likelihood:
///   1. top-level array — what the prompt asks for
///   2. `{"memories": [...]}` wrapper — common when models add a key
///   3. single object — common when only one memory is extracted
///
/// On failure the error names the *actual* JSON shape received (top-level
/// type, object keys), rather than just the last serde attempt's error,
/// so the WARN log is enough to diagnose the LLM's output without a repro.
fn parse_memories_json(raw: &str) -> Result<Vec<ParsedMemory>, AppError> {
    if let Ok(items) = serde_json::from_str::<Vec<ParsedMemory>>(raw) {
        return Ok(items);
    }

    #[derive(serde::Deserialize)]
    struct Wrapper {
        memories: Vec<ParsedMemory>,
    }
    if let Ok(w) = serde_json::from_str::<Wrapper>(raw) {
        return Ok(w.memories);
    }

    if let Ok(item) = serde_json::from_str::<ParsedMemory>(raw) {
        return Ok(vec![item]);
    }

    let shape = describe_json_shape(raw);
    let preview: String = raw.chars().take(500).collect();
    Err(AppError::Internal(format!(
        "Failed to parse Ollama output as memories: expected array, {{memories: [...]}}, or single object, got {shape}. Raw: {preview}"
    )))
}

fn describe_json_shape(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::Array(_)) => "array (items did not match memory schema)".to_string(),
        Ok(serde_json::Value::Object(map)) => {
            let keys: Vec<&str> = map.keys().take(8).map(|s| s.as_str()).collect();
            format!("object with keys [{}]", keys.join(", "))
        }
        Ok(serde_json::Value::String(_)) => "string".to_string(),
        Ok(serde_json::Value::Number(_)) => "number".to_string(),
        Ok(serde_json::Value::Bool(_)) => "boolean".to_string(),
        Ok(serde_json::Value::Null) => "null".to_string(),
        Err(e) => format!("invalid JSON ({e})"),
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/ingest/audio", post(ingest_audio))
        .route("/ingest/text", post(ingest_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_top_level_array() {
        let raw = r#"[
            {"content": "a", "type": "fact",     "tags": ["x"], "confidence": 0.9},
            {"content": "b", "type": "thought",  "tags": [],    "confidence": 0.5}
        ]"#;
        let out = parse_memories_json(raw).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].content, "a");
        assert!(matches!(out[0].memory_type, MemoryType::Fact));
        assert_eq!(out[1].content, "b");
        assert!(matches!(out[1].memory_type, MemoryType::Thought));
    }

    #[test]
    fn parses_memories_wrapper_object() {
        let raw = r#"{"memories": [
            {"content": "wrapped", "type": "fact", "tags": [], "confidence": 0.7}
        ]}"#;
        let out = parse_memories_json(raw).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content, "wrapped");
    }

    #[test]
    fn parses_single_object_as_one_item_vec() {
        let raw = r#"{"content": "solo", "type": "observation", "tags": ["t"], "confidence": 0.8}"#;
        let out = parse_memories_json(raw).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content, "solo");
        assert!(matches!(out[0].memory_type, MemoryType::Observation));
    }

    #[test]
    fn parses_empty_array() {
        let out = parse_memories_json("[]").unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn unknown_object_shape_error_names_keys_and_preserves_raw() {
        let raw = r#"{"items": [1, 2], "count": 2}"#;
        let err = parse_memories_json(raw).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("expected array"),
            "expected error to describe accepted shapes; got: {msg}"
        );
        assert!(
            msg.contains("object with keys"),
            "expected shape diagnostic; got: {msg}"
        );
        assert!(msg.contains("items"), "should list actual keys; got: {msg}");
        assert!(msg.contains("count"), "should list actual keys; got: {msg}");
        assert!(
            msg.contains(r#"{"items""#),
            "raw payload should appear in error; got: {msg}"
        );
    }

    #[test]
    fn invalid_json_error_describes_shape() {
        let raw = "not json at all";
        let err = parse_memories_json(raw).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("invalid JSON"),
            "expected invalid-JSON shape; got: {msg}"
        );
    }

    #[test]
    fn array_with_wrong_item_schema_error_describes_shape() {
        let raw = r#"[{"foo": "bar"}]"#;
        let err = parse_memories_json(raw).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("array"),
            "expected array shape diagnostic; got: {msg}"
        );
    }

    #[test]
    fn preview_truncates_to_500_chars_without_panic_on_multibyte() {
        let big = "é".repeat(2000);
        let raw = format!(r#"{{"weird": "{big}"}}"#);
        let err = parse_memories_json(&raw).unwrap_err();
        let _ = err.to_string();
    }

    #[test]
    fn unknown_memory_type_variant_coerces_to_thought() {
        let raw = r#"[
            {"content": "a", "type": "knowledge", "tags": [],    "confidence": 0.7},
            {"content": "b", "type": "fact",      "tags": ["x"], "confidence": 0.9}
        ]"#;
        let out = parse_memories_json(raw).unwrap();
        assert_eq!(out.len(), 2);
        assert!(
            matches!(out[0].memory_type, MemoryType::Thought),
            "unknown variant should coerce to Thought, got {:?}",
            out[0].memory_type
        );
        assert!(matches!(out[1].memory_type, MemoryType::Fact));
    }

    #[test]
    fn capitalized_memory_type_is_accepted_case_insensitively() {
        let raw = r#"[
            {"content": "a", "type": "Fact",        "tags": [], "confidence": 0.9},
            {"content": "b", "type": "OBSERVATION", "tags": [], "confidence": 0.5}
        ]"#;
        let out = parse_memories_json(raw).unwrap();
        assert!(matches!(out[0].memory_type, MemoryType::Fact));
        assert!(matches!(out[1].memory_type, MemoryType::Observation));
    }

    #[test]
    fn whitespace_in_memory_type_is_trimmed() {
        let raw = r#"[{"content": "a", "type": " thought ", "tags": [], "confidence": 0.5}]"#;
        let out = parse_memories_json(raw).unwrap();
        assert!(matches!(out[0].memory_type, MemoryType::Thought));
    }

    #[test]
    fn unknown_variant_in_single_object_form_also_coerces() {
        let raw = r#"{"content": "solo", "type": "insight", "tags": [], "confidence": 0.8}"#;
        let out = parse_memories_json(raw).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content, "solo");
        assert!(matches!(out[0].memory_type, MemoryType::Thought));
    }

    #[test]
    fn unknown_variant_in_memories_wrapper_coerces() {
        let raw = r#"{"memories": [
            {"content": "wrapped", "type": "summary", "tags": [], "confidence": 0.7}
        ]}"#;
        let out = parse_memories_json(raw).unwrap();
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].memory_type, MemoryType::Thought));
    }
}
