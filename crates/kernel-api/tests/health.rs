//! Wave 0 RED — SELF-04 / D-04 public GET /health contract.
//!
//! Stays red until a later plan implements the health handler.
//! Store-unreachable uses an unused local port; `ecomrust-postgres` stays up on 5432.

mod common;

use common::{require_database_url, SchemaGuard};
use serde_json::Value;

/// Placeholder until kernel-api exposes GET /health.
///
/// Production must return `(status_code, json_body)` for the public health route.
async fn get_health(_database_url: &str) -> Result<(u16, Value), String> {
    Err("Wave 0: GET /health is not implemented".into())
}

/// Same placeholder pointed at an unreachable store (unused local port 127.0.0.1:1).
///
/// Does not stop `ecomrust-postgres` on 5432. Stimulus: closed/unused localhost port.
async fn get_health_store_unreachable() -> Result<(u16, Value), String> {
    let _stimulus = "postgres://ecomrust_wave0@127.0.0.1:1/ecomrust";
    Err("Wave 0: GET /health store-unreachable path is not implemented".into())
}

fn assert_public_health_shape(body: &Value) {
    let obj = body
        .as_object()
        .expect("health body must be a JSON object");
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
