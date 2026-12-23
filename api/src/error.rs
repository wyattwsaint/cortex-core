use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Bad request: {0}")]
    BadRequest(String),

    #[error("Unauthorized: {0}")]
    Unauthorized(String),

    /// Authenticated, and refused. Kept distinct from `NotFound` so that a
    /// caller denied a Memory outside its Realm learns access was refused
    /// rather than that the Memory does not exist (spec user story 35).
    #[error("Forbidden: {0}")]
    Forbidden(String),

    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("JWT error: {0}")]
    Jwt(#[from] jsonwebtoken::errors::Error),

    #[error("Internal error: {0}")]
    Internal(String),

    #[error("Embedding service error: {0}")]
    Embedding(String),

    #[allow(dead_code)]
    #[error("Transcription error: {0}")]
    Transcription(String),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            AppError::NotFound(msg) => (StatusCode::NOT_FOUND, msg.clone()),
            AppError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg.clone()),
            AppError::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg.clone()),
            AppError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg.clone()),
            AppError::Database(e) => {
                tracing::error!("Database error: {e:?}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_string(),
                )
            }
            AppError::Jwt(_) => (StatusCode::UNAUTHORIZED, "Invalid token".to_string()),
            AppError::Internal(msg) => {
                tracing::error!("Internal error: {msg}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_string(),
                )
            }
            AppError::Embedding(msg) => {
                tracing::error!("Embedding error: {msg}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Embedding service unavailable".to_string(),
                )
            }
            AppError::Transcription(msg) => {
                tracing::error!("Transcription error: {msg}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Transcription service unavailable".to_string(),
                )
            }
        };

        let body = json!({
            "error": message,
        });

        (status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use http_body_util::BodyExt;

    async fn body_to_string(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[test]
    fn not_found_display_and_debug() {
        let err = AppError::NotFound("user 42".to_string());
        let display = err.to_string();
        assert!(display.contains("Not found"));
        assert!(display.contains("user 42"));
        let debug = format!("{err:?}");
        assert!(!debug.is_empty());
        assert!(debug.contains("NotFound"));
    }

    #[test]
    fn bad_request_display_and_debug() {
        let err = AppError::BadRequest("missing field".to_string());
        let display = err.to_string();
        assert!(display.contains("Bad request"));
        assert!(display.contains("missing field"));
        let debug = format!("{err:?}");
        assert!(debug.contains("BadRequest"));
    }

    #[test]
    fn unauthorized_display_and_debug() {
        let err = AppError::Unauthorized("no token".to_string());
        let display = err.to_string();
        assert!(display.contains("Unauthorized"));
        assert!(display.contains("no token"));
        let debug = format!("{err:?}");
        assert!(debug.contains("Unauthorized"));
    }

    #[test]
    fn forbidden_display_and_debug() {
        let err = AppError::Forbidden("outside your realm".to_string());
        let display = err.to_string();
        assert!(display.contains("Forbidden"));
        assert!(display.contains("outside your realm"));
        let debug = format!("{err:?}");
        assert!(debug.contains("Forbidden"));
    }

    #[test]
    fn database_variant_constructs_via_from() {
        let err: AppError = sqlx::Error::RowNotFound.into();
        assert!(matches!(err, AppError::Database(_)));
        let display = err.to_string();
        assert!(display.contains("Database error"));
        let debug = format!("{err:?}");
        assert!(debug.contains("Database"));
    }

    #[test]
    fn jwt_variant_constructs_via_from() {
        let jwt_err: jsonwebtoken::errors::Error =
            jsonwebtoken::errors::ErrorKind::InvalidToken.into();
        let err: AppError = jwt_err.into();
        assert!(matches!(err, AppError::Jwt(_)));
        let display = err.to_string();
        assert!(display.contains("JWT error"));
        let debug = format!("{err:?}");
        assert!(debug.contains("Jwt"));
    }

    #[test]
    fn internal_display_and_debug() {
        let err = AppError::Internal("kaboom".to_string());
        let display = err.to_string();
        assert!(display.contains("Internal error"));
        assert!(display.contains("kaboom"));
        let debug = format!("{err:?}");
        assert!(debug.contains("Internal"));
    }

    #[test]
    fn embedding_display_and_debug() {
        let err = AppError::Embedding("ollama down".to_string());
        let display = err.to_string();
        assert!(display.contains("Embedding service error"));
        assert!(display.contains("ollama down"));
        let debug = format!("{err:?}");
        assert!(debug.contains("Embedding"));
    }

    #[test]
    fn transcription_display_and_debug() {
        let err = AppError::Transcription("whisper failed".to_string());
        let display = err.to_string();
        assert!(display.contains("Transcription error"));
        assert!(display.contains("whisper failed"));
        let debug = format!("{err:?}");
        assert!(debug.contains("Transcription"));
    }

    #[tokio::test]
    async fn not_found_into_response_returns_404_with_message() {
        let resp = AppError::NotFound("widget".to_string()).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("widget"));
    }

    #[tokio::test]
    async fn bad_request_into_response_returns_400_with_message() {
        let resp = AppError::BadRequest("oops".to_string()).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("oops"));
    }

    #[tokio::test]
    async fn unauthorized_into_response_returns_401_with_message() {
        let resp = AppError::Unauthorized("nope".to_string()).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("nope"));
    }

    /// Denial must be distinguishable from absence: 403 carries the refusal,
    /// 404 carries "no such row", and neither is spelled as the other.
    #[tokio::test]
    async fn forbidden_into_response_returns_403_with_message() {
        let resp = AppError::Forbidden("outside your realm".to_string()).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("outside your realm"));
    }

    #[tokio::test]
    async fn database_into_response_returns_500_with_generic_message() {
        let resp: Response = AppError::Database(sqlx::Error::RowNotFound).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.contains("Internal server error"));
    }

    #[tokio::test]
    async fn jwt_into_response_returns_401_invalid_token() {
        let jwt_err: jsonwebtoken::errors::Error =
            jsonwebtoken::errors::ErrorKind::InvalidToken.into();
        let resp = AppError::Jwt(jwt_err).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("Invalid token"));
    }

    #[tokio::test]
    async fn internal_into_response_returns_500_with_generic_message() {
        let resp = AppError::Internal("secret leak detail".to_string()).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.contains("Internal server error"));
        assert!(!body.contains("secret leak detail"));
    }

    #[tokio::test]
    async fn embedding_into_response_returns_503() {
        let resp = AppError::Embedding("ollama down".to_string()).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("Embedding service unavailable"));
    }

    #[tokio::test]
    async fn transcription_into_response_returns_503() {
        let resp = AppError::Transcription("whisper failed".to_string()).into_response();
        let (status, body) = body_to_string(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("Transcription service unavailable"));
    }
}
