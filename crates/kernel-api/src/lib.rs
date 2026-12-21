//! HTTP API composition root for the ecomrust kernel.
//!
//! Phase 1 exposes only public `GET /health`. Auth, OpenAPI, `/metrics`, and
//! `/v1` routes stay out of this milestone (D-04, D-12).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod health;

pub use config::{Config, ConfigError};
pub use health::{AppState, HealthStatus, health};

use axum::Router;
use axum::routing::get;
use http::header::{AUTHORIZATION, COOKIE};
use storage_postgres::PgStore;
use tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer;
use tower_http::trace::TraceLayer;

/// Builds the Phase 1 Axum router: `GET /health` only.
#[must_use]
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .layer(SetSensitiveRequestHeadersLayer::new(vec![
            AUTHORIZATION,
            COOKIE,
        ]))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Connects to Postgres from [`Config`] and builds the Phase 1 router.
///
/// # Errors
///
/// Returns when the store cannot be reached during startup. Missing
/// `DATABASE_URL` is rejected by [`Config::from_env`] before this is called.
pub async fn build_app(config: &Config) -> Result<Router, anyhow::Error> {
    let store = PgStore::connect(config.database_url())
        .await
        .map_err(|e| anyhow::anyhow!("store connect failed: {e}"))?;
    Ok(router(AppState::new(store)))
}

/// Connects using an explicit URL (integration tests).
///
/// # Errors
///
/// Propagates store connection failures. Empty URLs fail closed at the pool.
pub async fn build_app_from_url(url: &str) -> Result<Router, anyhow::Error> {
    let store = PgStore::connect(url)
        .await
        .map_err(|e| anyhow::anyhow!("store connect failed: {e}"))?;
    Ok(router(AppState::new(store)))
}
