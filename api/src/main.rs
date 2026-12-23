mod auth;
mod authored;
mod common;
mod config;
mod contexts;
mod embeddings;
mod error;
mod ingest;
mod memories;
mod realm;
mod search;
mod sequester;
mod sessions;
mod sources;
mod state;

#[cfg(test)]
mod integration_tests;
// Only where the operator-run SQL it compiles in is present: see build.rs.
#[cfg(all(test, backfill_sql))]
mod realm_backfill_tests;

use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use sqlx::postgres::PgPoolOptions;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::state::AppState;

#[tokio::main]
async fn main() {
    // Load .env
    dotenvy::dotenv().ok();

    // Init tracing
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .json()
        .init();

    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Configuration error: {e}");
            std::process::exit(1);
        }
    };

    // Database pool
    let pool = match connect_database(&config.database_url).await {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!("Database connection error: {e}");
            std::process::exit(1);
        }
    };

    // Run migrations
    if let Err(e) = sqlx::migrate!("./migrations").run(&pool).await {
        eprintln!("Migration error: {e}");
        std::process::exit(1);
    }

    tracing::info!("Migrations applied successfully");

    let state = match AppState::new(pool, config.clone()) {
        Ok(state) => state,
        Err(e) => {
            eprintln!("Failed to initialize application state: {e}");
            std::process::exit(1);
        }
    };

    // Build router
    let api_v1 = Router::new()
        .route("/health", get(health))
        .merge(auth::router())
        .merge(memories::router())
        .merge(contexts::router())
        .merge(sessions::router())
        .merge(sources::router())
        .merge(search::router())
        .merge(ingest::router())
        .with_state(state.clone());

    let app = Router::new()
        .nest("/api/v1", api_v1)
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive());

    let addr = config.listen_addr();
    tracing::info!("Cortex API listening on {addr}");

    let listener = match bind_listener(&addr).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("Failed to bind to {addr}: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = serve_app(listener, app).await {
        eprintln!("Server error: {e}");
        std::process::exit(1);
    }
}

async fn connect_database(database_url: &str) -> Result<sqlx::PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(10)
        .connect(database_url)
        .await
}

async fn bind_listener(addr: &str) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(addr).await
}

async fn serve_app(listener: tokio::net::TcpListener, app: Router) -> std::io::Result<()> {
    axum::serve(listener, app).await
}

async fn health(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_seconds": state.uptime_seconds(),
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connect_database_returns_error_on_invalid_url() {
        let result = connect_database("not-a-valid-postgres-url").await;
        assert!(
            result.is_err(),
            "expected an error for an invalid database URL"
        );
    }

    #[tokio::test]
    async fn connect_database_returns_error_on_wrong_scheme() {
        let result = connect_database("mysql://localhost:3306/db").await;
        assert!(
            result.is_err(),
            "expected an error for a non-postgres URL scheme"
        );
    }

    #[tokio::test]
    async fn bind_listener_returns_error_on_invalid_address() {
        let result = bind_listener("not-a-valid-address").await;
        assert!(
            result.is_err(),
            "expected an error for an unparseable bind address"
        );
    }

    #[tokio::test]
    async fn bind_listener_succeeds_on_ephemeral_port() {
        let result = bind_listener("127.0.0.1:0").await;
        assert!(
            result.is_ok(),
            "expected successful bind on ephemeral port, got {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn serve_app_accepts_tcp_connections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("ephemeral bind should succeed");
        let addr = listener
            .local_addr()
            .expect("listener should have a local addr");
        let app = Router::new().route("/ping", get(|| async { "pong" }));

        let server = tokio::spawn(serve_app(listener, app));

        let conn = tokio::net::TcpStream::connect(addr).await;
        assert!(
            conn.is_ok(),
            "expected serve_app to accept TCP connections, got {:?}",
            conn.err()
        );

        server.abort();
    }
}
