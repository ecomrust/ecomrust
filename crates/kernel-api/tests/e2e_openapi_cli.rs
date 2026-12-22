//! End-to-end test for OpenAPI 3.1.0 spec endpoint.

use axum::body::{Body, to_bytes};
use http::{Request, StatusCode};
use kernel_api::build_app_from_url;
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn openapi_spec_is_valid_3_1_and_lists_core_paths() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let app = build_app_from_url(&url).await.expect("build app");

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let doc: Value = serde_json::from_slice(&bytes).expect("valid JSON");

    assert_eq!(doc["openapi"], "3.1.0");
    assert_eq!(doc["info"]["title"], "ecomrust kernel API");
    assert!(doc["paths"]["/v1/orders"].is_object());
    assert!(doc["paths"]["/v1/products"].is_object());
    assert!(doc["paths"]["/v1/outbox"].is_object());
    assert!(doc["paths"]["/v1/audit"].is_object());
    assert!(doc["paths"]["/v1/plugins"].is_object());
}
