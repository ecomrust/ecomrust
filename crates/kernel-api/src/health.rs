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

use crate::config::RazorpayConfig;

/// Public health JSON: only `status` and `version` (D-04, D-11).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HealthStatus {
    /// `"ok"` when the store answers `SELECT 1`; `"unavailable"` otherwise.
    pub status: &'static str,
    /// `kernel-api` crate version from `CARGO_PKG_VERSION`.
    pub version: &'static str,
}

/// Shared application state for HTTP routes.
#[derive(Clone)]
pub struct AppState {
    store: PgStore,
    session_cookie_secure: bool,
    bootstrap_token: Option<String>,
    media_dir: Option<std::path::PathBuf>,
    razorpay: Option<RazorpayConfig>,
}

impl AppState {
    /// Wraps a connected [`PgStore`] for the router.
    ///
    /// The session cookie is not marked `Secure`. Call
    /// [`Self::with_secure_session_cookie`] when the process is served over TLS.
    /// First-headquarters bootstrap stays closed until
    /// [`Self::with_bootstrap_token`] installs a non-empty operator token.
    #[must_use]
    pub fn new(store: PgStore) -> Self {
        Self {
            store,
            session_cookie_secure: false,
            bootstrap_token: None,
            media_dir: None,
            razorpay: None,
        }
    }

    /// Installs optional Razorpay test-mode configuration.
    #[must_use]
    pub fn with_razorpay(mut self, razorpay: Option<RazorpayConfig>) -> Self {
        self.razorpay = razorpay;
        self
    }

    /// Optional Razorpay test-mode configuration.
    #[must_use]
    pub fn razorpay(&self) -> Option<&RazorpayConfig> {
        self.razorpay.as_ref()
    }

    /// Sets the directory that holds product media bytes.
    ///
    /// `None` or an empty path leaves media storage unconfigured. Media attach and
    /// download then fail closed with `503 Service Unavailable`.
    #[must_use]
    pub fn with_media_dir(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.media_dir = dir.filter(|p| !p.as_os_str().is_empty());
        self
    }

    /// Configured product media directory, when media storage is enabled.
    #[must_use]
    pub fn media_dir(&self) -> Option<&std::path::Path> {
        self.media_dir.as_deref()
    }

    /// Sets whether `Set-Cookie` for the staff session includes `Secure`.
    #[must_use]
    pub fn with_secure_session_cookie(mut self, secure: bool) -> Self {
        self.session_cookie_secure = secure;
        self
    }

    /// Installs the operator token required for the first headquarters hire.
    ///
    /// An empty string is treated as missing and keeps bootstrap closed.
    #[must_use]
    pub fn with_bootstrap_token(mut self, token: Option<String>) -> Self {
        self.bootstrap_token = token.filter(|value| !value.is_empty());
        self
    }

    /// Shared store handle.
    #[must_use]
    pub fn store(&self) -> &PgStore {
        &self.store
    }

    /// Whether the staff session cookie should include `Secure`.
    #[must_use]
    pub fn session_cookie_secure(&self) -> bool {
        self.session_cookie_secure
    }

    /// Operator bootstrap token, when configured.
    #[must_use]
    pub fn bootstrap_token(&self) -> Option<&str> {
        self.bootstrap_token.as_deref()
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
