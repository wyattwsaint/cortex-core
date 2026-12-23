use std::time::{Duration, Instant};

use moka::future::Cache;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// Hard upper bound on characters sent to the embedding model. Ollama's default
/// `num_ctx` for nomic-embed-text is 2048 tokens. URL-heavy or dense content
/// tokenizes well under 3 chars/token, so we cap at 4000 chars to leave a
/// safety margin. Long emails and transcripts get their tail truncated, but
/// the head carries the bulk of the semantic signal.
const MAX_EMBED_CHARS: usize = 4000;

#[derive(Clone)]
pub struct EmbeddingClient {
    client: Client,
    url: String,
    model: String,
    cache: Cache<String, Vec<f32>>,
}

#[derive(Serialize)]
struct EmbedRequest {
    model: String,
    input: String,
}

#[derive(Deserialize)]
struct EmbedResponse {
    embeddings: Vec<Vec<f32>>,
}

impl EmbeddingClient {
    pub fn new(ollama_url: &str, model: &str, request_timeout: Duration) -> Result<Self, AppError> {
        let cache: Cache<String, Vec<f32>> = Cache::builder()
            .max_capacity(5_000)
            .time_to_idle(Duration::from_secs(60 * 60 * 24))
            .build();

        let client = Client::builder()
            .timeout(request_timeout)
            .build()
            .map_err(|e| AppError::Embedding(format!("failed to build reqwest client: {e}")))?;

        Ok(Self {
            client,
            url: format!("{ollama_url}/api/embed"),
            model: model.to_string(),
            cache,
        })
    }

    pub async fn embed(&self, text: &str) -> Result<Vec<f32>, AppError> {
        let total_start = Instant::now();
        // Truncate at a char boundary (not byte) to avoid splitting UTF-8.
        let input: String = text.chars().take(MAX_EMBED_CHARS).collect();
        let input_chars = input.chars().count();
        let key = input.clone();
        if let Some(cached) = self.cache.get(&key).await {
            tracing::info!(
                target: "cortex_api::perf",
                phase = "embed",
                outcome = "cache_hit",
                input_chars = input_chars,
                total_ms = total_start.elapsed().as_secs_f64() * 1000.0,
            );
            return Ok(cached);
        }

        let ollama_start = Instant::now();
        let resp = self
            .client
            .post(&self.url)
            .json(&EmbedRequest {
                model: self.model.clone(),
                input,
            })
            .send()
            .await
            .map_err(|e| AppError::Embedding(e.to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::Embedding(format!(
                "Ollama returned {status}: {body}"
            )));
        }

        let data: EmbedResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Embedding(e.to_string()))?;
        let ollama_ms = ollama_start.elapsed().as_secs_f64() * 1000.0;

        let vec = data
            .embeddings
            .into_iter()
            .next()
            .ok_or_else(|| AppError::Embedding("No embedding returned".to_string()))?;

        self.cache.insert(key, vec.clone()).await;
        tracing::info!(
            target: "cortex_api::perf",
            phase = "embed",
            outcome = "cache_miss",
            input_chars = input_chars,
            ollama_ms = ollama_ms,
            total_ms = total_start.elapsed().as_secs_f64() * 1000.0,
        );
        Ok(vec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn embed_returns_error_when_ollama_exceeds_request_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/embed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(500))
                    .set_body_json(json!({ "embeddings": [vec![0.1f32; 4]] })),
            )
            .mount(&server)
            .await;

        let client = EmbeddingClient::new(&server.uri(), "test-model", Duration::from_millis(50))
            .expect("client builder should succeed");
        let started = Instant::now();
        let err = client
            .embed("hello world")
            .await
            .expect_err("expected embedding error due to request timeout");

        assert!(
            started.elapsed() < Duration::from_millis(450),
            "embed should fail fast once the request timeout is hit, took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, AppError::Embedding(_)),
            "expected AppError::Embedding, got {err:?}"
        );
    }

    #[test]
    fn new_returns_ok_for_valid_inputs() {
        let result = EmbeddingClient::new(
            "http://localhost:11434",
            "test-model",
            Duration::from_secs(5),
        );
        assert!(
            result.is_ok(),
            "EmbeddingClient::new should return Ok for valid inputs, got {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn embed_succeeds_within_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/embed"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "embeddings": [vec![0.25f32; 3]]
            })))
            .mount(&server)
            .await;

        let client = EmbeddingClient::new(&server.uri(), "test-model", Duration::from_secs(5))
            .expect("client builder should succeed");
        let vec = client
            .embed("hello")
            .await
            .expect("embedding should succeed");
        assert_eq!(vec, vec![0.25f32; 3]);
    }
}
