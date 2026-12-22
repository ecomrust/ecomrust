//! HTTP API composition root for the ecomrust kernel.
//!
//! `GET /health` stays public. Staff sign-in, the session probe, and sign-out
//! are `POST`, `GET`, and `DELETE` `/v1/session`. OpenAPI and `/metrics` stay out.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod health;
mod session;

pub use config::{Config, ConfigError};
pub use health::{AppState, HealthStatus, health};

use axum::Router;
use axum::routing::{get, post};
use http::header::{AUTHORIZATION, COOKIE};
use storage_postgres::PgStore;
use tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer;
use tower_http::trace::TraceLayer;

/// Builds the Axum router: public health plus the staff session routes.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route(
            "/v1/session",
            post(session::login_route)
                .get(session::whoami)
                .delete(session::logout_route),
        )
        .layer(SetSensitiveRequestHeadersLayer::new(vec![
            AUTHORIZATION,
            COOKIE,
        ]))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Connects to Postgres from [`Config`] and builds the router.
///
/// # Errors
///
/// Returns when the store cannot be reached during startup. Missing
/// `DATABASE_URL` is rejected by [`Config::from_env`] before this is called.
pub async fn build_app(config: &Config) -> Result<Router, anyhow::Error> {
    let store = PgStore::connect(config.database_url())
        .await
        .map_err(|e| anyhow::anyhow!("store connect failed: {e}"))?;
    Ok(router(
        AppState::new(store).with_secure_session_cookie(config.session_cookie_secure()),
    ))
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
