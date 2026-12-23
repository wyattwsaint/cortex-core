use argon2::{Argon2, PasswordHash, PasswordVerifier};
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::realm::RealmAccess;
use crate::state::AppState;

use super::jwt::create_token;

#[derive(Deserialize)]
pub struct TokenRequest {
    pub api_key: String,
}

#[derive(Serialize)]
pub struct TokenResponse {
    pub token: String,
    pub expires_in_seconds: i64,
}

async fn exchange_token(
    State(state): State<AppState>,
    Json(req): Json<TokenRequest>,
) -> Result<Json<TokenResponse>, AppError> {
    // Look up the client by API key (verify with argon2)
    let clients = sqlx::query_as::<_, ApiClientRow>(
        "SELECT id, name, key_hash, scopes, is_active, write_realm, read_realms
         FROM api_clients WHERE is_active = true",
    )
    .fetch_all(state.pool())
    .await?;

    let argon2 = Argon2::default();
    let matched = clients.into_iter().find(|c| {
        PasswordHash::new(&c.key_hash)
            .ok()
            .and_then(|hash| argon2.verify_password(req.api_key.as_bytes(), &hash).ok())
            .is_some()
    });

    let client = matched.ok_or_else(|| AppError::Unauthorized("Invalid API key".to_string()))?;

    let scopes: Vec<String> = serde_json::from_value(client.scopes.clone()).unwrap_or_default();

    // A malformed stored realm fails the exchange rather than issuing a token
    // that carries it — a credential whose realm we cannot read is a credential
    // whose blast radius we cannot describe. It is reported as an internal
    // error, not a bad request: the caller sent nothing wrong, our own row is
    // malformed.
    let realms =
        RealmAccess::from_columns(client.write_realm, client.read_realms).map_err(|e| {
            AppError::Internal(format!(
                "Client {} has an unreadable realm: {e}",
                client.name
            ))
        })?;

    // The second door: a row that carries no realm is never issued
    // a token at all, so an unrotated credential fails at the one call it makes
    // rather than on every call after it. The middleware refuses the same shape
    // again on each request — a token minted before this deploy, or by any
    // other route, is still stopped.
    //
    // Realm-less means an empty read set, and only that — the single
    // definition both doors use, stated in `RealmAccess::is_realmless`. A
    // read-only row (no write realm, non-empty read set) is a coherent
    // credential and is minted one: it reads, and is refused at the write.
    if realms.is_realmless() {
        return Err(AppError::Forbidden(format!(
            "Client {} carries no realm and must be reissued with one",
            client.name
        )));
    }

    let expiry_hours = state.config().jwt_expiry_hours;
    let token = create_token(
        client.id,
        &client.name,
        &scopes,
        &realms,
        &state.config().jwt_secret,
        expiry_hours,
    )?;

    Ok(Json(TokenResponse {
        token,
        expires_in_seconds: expiry_hours * 3600,
    }))
}

#[derive(sqlx::FromRow)]
struct ApiClientRow {
    id: uuid::Uuid,
    name: String,
    key_hash: String,
    scopes: serde_json::Value,
    #[allow(dead_code)]
    is_active: bool,
    write_realm: Option<String>,
    read_realms: Vec<String>,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/auth/token", post(exchange_token))
}
