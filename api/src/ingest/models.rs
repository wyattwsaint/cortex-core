use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Serialize)]
pub struct IngestJob {
    pub job_id: Uuid,
    pub status: IngestStatus,
    pub source_id: Option<Uuid>,
    pub memories_created: Option<i32>,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum IngestStatus {
    Queued,
    Processing,
    Completed,
    Failed,
}

#[derive(Debug, Deserialize)]
pub struct IngestTextRequest {
    pub content: String,
    pub origin: Option<String>,
    pub context_id: Option<Uuid>,
}
