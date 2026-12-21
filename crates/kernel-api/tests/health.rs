//! SELF-04 / D-04 public GET /health contract against ecomrust-postgres.
//!
//! Store-unreachable uses unused local port 127.0.0.1:1; the shared container
//! stays up on 5432.

mod common;

use axum::body::Body;
use axum::http::Request;
use common::{SchemaGuard, require_database_url};
use kernel_api::{AppState, router};
use serde_json::Value;
use storage_postgres::PgStore;
use storage_postgres::sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

async fn get_health(database_url: &str) -> Result<(u16, Value), String> {
    let store = PgStore::connect(database_url)
        .await
        .map_err(|e| format!("store connect: {e}"))?;
    let app = router(AppState::new(store));
    request_health(app).await
}

/// Stimulus: unused localhost port 127.0.0.1:1 — does not stop ecomrust-postgres.
async fn get_health_store_unreachable() -> Result<(u16, Value), String> {
    let unreachable = "postgres://ecomrust_wave0@127.0.0.1:1/ecomrust";
    // Lazy pool: no TCP until SELECT 1, so the handler returns 503 without
    // failing at AppState construction and without stopping the shared container.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(1))
        .connect_lazy(unreachable)
        .map_err(|e| format!("lazy pool: {e}"))?;
    let app = router(AppState::new(PgStore::from_pool(pool)));
    request_health(app).await
}

async fn request_health(app: axum::Router) -> Result<(u16, Value), String> {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .map_err(|e| format!("build request: {e}"))?,
        )
        .await
        .map_err(|e| format!("oneshot: {e}"))?;
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .map_err(|e| format!("body: {e}"))?;
    let body: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("json: {e}; raw={bytes:?}"))?;
    Ok((status, body))
}

fn assert_public_health_shape(body: &Value) {
    let obj = body.as_object().expect("health body must be a JSON object");
    assert_eq!(
        obj.len(),
        2,
        "health body keys must be only status and version"
    );
    assert!(obj.contains_key("status"), "missing status");
    assert!(obj.contains_key("version"), "missing version");
    let serialized = body.to_string();
    for secret in [
        "DATABASE_URL",
        "password",
        "Authorization",
        "cookie",
        "session",
        "postgres://",
    ] {
        assert!(
            !serialized.contains(secret),
            "health body must not contain secret fragment {secret}"
        );
    }
}

#[tokio::test]
async fn health_returns_200_ok_when_process_up_and_store_answers_select_1() {
    let url = require_database_url();
    let _schema = SchemaGuard::create().await;

    let (status, body) = get_health(&url)
        .await
        .expect("GET /health must succeed when store answers SELECT 1");
    assert_eq!(status, 200);
    assert_eq!(body["status"], "ok");
    assert!(body["version"].is_string());
    assert_public_health_shape(&body);
}

#[tokio::test]
async fn health_returns_503_unavailable_when_store_unreachable_on_unused_local_port() {
    // Stimulus: unused localhost port 127.0.0.1:1 — ecomrust-postgres stays on 5432.
    let (status, body) = get_health_store_unreachable()
        .await
        .expect("GET /health must respond when store is unreachable");
    assert_eq!(status, 503);
    assert_eq!(body["status"], "unavailable");
    assert_public_health_shape(&body);
}

#[tokio::test]
async fn concurrent_health_requests_keep_public_shape_without_secrets() {
    let url = require_database_url();
    let _schema = SchemaGuard::create().await;

    let a = get_health(&url);
    let b = get_health(&url);
    let (ra, rb) = tokio::join!(a, b);

    let (status_a, body_a) = ra.expect("first concurrent health");
    let (status_b, body_b) = rb.expect("second concurrent health");
    assert_eq!(status_a, 200);
    assert_eq!(status_b, 200);
    assert_public_health_shape(&body_a);
    assert_public_health_shape(&body_b);
}
