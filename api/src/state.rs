use sqlx::PgPool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::embeddings::EmbeddingClient;
use crate::error::AppError;

const EMBEDDING_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct AppState {
    inner: Arc<AppStateInner>,
}

struct AppStateInner {
    pub pool: PgPool,
    pub config: Config,
    pub embedding_client: EmbeddingClient,
    pub started_at: Instant,
}

impl AppState {
    pub fn new(pool: PgPool, config: Config) -> Result<Self, AppError> {
        let embedding_client = EmbeddingClient::new(
            &config.ollama_url,
            &config.ollama_embed_model,
            EMBEDDING_REQUEST_TIMEOUT,
        )?;
        Ok(Self {
            inner: Arc::new(AppStateInner {
                pool,
                config,
                embedding_client,
                started_at: Instant::now(),
            }),
        })
    }

    pub fn pool(&self) -> &PgPool {
        &self.inner.pool
    }

    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    pub fn embedding_client(&self) -> &EmbeddingClient {
        &self.inner.embedding_client
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.inner.started_at.elapsed().as_secs()
    }
}
