//! Public unauthenticated `GET /health` handler (D-04, SELF-04).
//!
//! Body is limited to `status` and `version`. Store reachability is proven with
//! `SELECT 1` against the shared pool — process-up alone is never "ok".

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;
use storage_postgres::PgStore;
use storage_postgres::sqlx;
use tracing::warn;

/// Public health JSON: only `status` and `version` (D-04, D-11).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HealthStatus {
    /// `"ok"` when the store answers `SELECT 1`; `"unavailable"` otherwise.
    pub status: &'static str,
    /// `kernel-api` crate version from `CARGO_PKG_VERSION`.
    pub version: &'static str,
}

/// Shared application state for Phase 1 routes.
#[derive(Clone)]
pub struct AppState {
    store: PgStore,
}

impl AppState {
    /// Wraps a connected [`PgStore`] for the router.
    #[must_use]
    pub fn new(store: PgStore) -> Self {
        Self { store }
    }

    /// Shared store handle (tests / future routes).
    #[must_use]
    pub fn store(&self) -> &PgStore {
        &self.store
    }
}

/// `GET /health` — 200 + `ok` when `SELECT 1` succeeds; 503 + `unavailable` otherwise.
pub async fn health(State(state): State<AppState>) -> (StatusCode, Json<HealthStatus>) {
    let version = env!("CARGO_PKG_VERSION");
    match ping_store(&state.store).await {
        Ok(()) => (
            StatusCode::OK,
            Json(HealthStatus {
                status: "ok",
                version,
            }),
        ),
        Err(_) => {
            // Do not log connection strings, passwords, or env values (D-11).
            warn!("health store ping failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(HealthStatus {
                    status: "unavailable",
                    version,
                }),
            )
        }
    }
}

/// Runs `SELECT 1` against the pool. Failure means the store is unreachable.
async fn ping_store(store: &PgStore) -> Result<(), sqlx::Error> {
    let _: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(store.pool())
        .await?;
    Ok(())
}
