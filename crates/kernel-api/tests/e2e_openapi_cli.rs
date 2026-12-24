//! End-to-end test for OpenAPI 3.1.0 specification completeness.

use axum::body::{Body, to_bytes};
use http::{Request, StatusCode};
use kernel_api::build_app_from_url;
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn openapi_spec_is_valid_3_1_and_lists_all_mounted_paths() {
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

    for path in [
        "/health",
        "/v1/openapi.json",
        "/v1/session",
        "/v1/vendors",
        "/v1/vendors/{id}",
        "/v1/vendors/{id}/groups",
        "/v1/vendors/{id}/employees",
        "/v1/warehouses",
        "/v1/warehouses/{id}",
        "/v1/products",
        "/v1/products/{id}",
        "/v1/products/{id}/media",
        "/v1/products/{id}/media/{media_id}",
        "/v1/products/{id}/media/{media_id}/content",
        "/v1/store/products",
        "/v1/store/products/{id}",
        "/v1/store/products/{id}/media",
        "/v1/store/products/{id}/media/{media_id}/content",
        "/v1/store/checkout",
        "/v1/store/orders/{id}",
        "/v1/catalog/warehouses",
        "/v1/inventory/{warehouse_id}/{product_id}",
        "/v1/reservations",
        "/v1/reservations/{id}/release",
        "/v1/reservations/{id}/commit",
        "/v1/orders",
        "/v1/orders/{id}",
        "/v1/orders/{id}/authorize",
        "/v1/orders/{id}/capture",
        "/v1/orders/{id}/pay",
        "/v1/orders/{id}/fulfill",
        "/v1/orders/{id}/fulfillments",
        "/v1/orders/{id}/returns",
        "/v1/orders/{id}/cancel",
        "/v1/order-drafts",
        "/v1/order-drafts/{id}",
        "/v1/order-drafts/{id}/place",
        "/v1/order-drafts/{id}/cancel",
        "/v1/promotions",
        "/v1/shipping-rates",
        "/v1/orders/{id}/promotion",
        "/v1/orders/{id}/shipping-quote",
        "/v1/outbox",
        "/v1/audit",
        "/v1/webhooks",
        "/v1/webhooks/{id}/disable",
        "/v1/payments/sandbox",
        "/v1/plugins",
        "/v1/plugins/seams",
        "/v1/plugins/inspect",
        "/v1/plugins/install",
        "/v1/plugins/swap",
        "/v1/plugins/{id}",
    ] {
        assert!(
            doc["paths"][path].is_object(),
            "OpenAPI spec must document mounted route {path}"
        );
    }

    assert!(
        !doc["paths"]["/v1/store/products/{id}/media/{media_id}"].is_object(),
        "OpenAPI spec must not document a public single-media metadata route"
    );

    let fulfill_summary = doc["paths"]["/v1/orders/{id}/fulfill"]["post"]["summary"]
        .as_str()
        .expect("published compatibility fulfill summary");
    assert!(
        !fulfill_summary.contains("commit reservation"),
        "published compatibility fulfill summary must not claim a stock commit: {fulfill_summary}"
    );
    assert!(
        fulfill_summary.contains("paid order is fulfilled")
            && fulfill_summary.contains("every still-open line is closed"),
        "published compatibility fulfill summary must say the paid order is fulfilled and every still-open line is closed: {fulfill_summary}"
    );
    let return_summary = doc["paths"]["/v1/orders/{id}/returns"]["post"]["summary"]
        .as_str()
        .expect("published return summary");
    assert!(
        return_summary.contains("installed payment plugin"),
        "published return summary must say a recorded refund calls an installed payment plugin: {return_summary}"
    );
    let webhook_summary = doc["paths"]["/v1/webhooks"]["post"]["summary"]
        .as_str()
        .expect("published webhook summary");
    assert!(
        webhook_summary.contains("signing secret once"),
        "published webhook summary must say the secret is returned once: {webhook_summary}"
    );
    let checkout_summary = doc["paths"]["/v1/store/checkout"]["post"]["summary"]
        .as_str()
        .expect("published guest checkout summary");
    assert!(
        checkout_summary.contains("no staff session"),
        "guest checkout summary must say no staff session: {checkout_summary}"
    );
    let confirm_summary = doc["paths"]["/v1/store/orders/{id}"]["get"]["summary"]
        .as_str()
        .expect("published guest confirmation summary");
    assert!(
        confirm_summary.contains("no staff session"),
        "guest confirmation summary must say no staff session: {confirm_summary}"
    );
    let list_orders_summary = doc["paths"]["/v1/orders"]["get"]["summary"]
        .as_str()
        .expect("published staff list orders summary");
    assert!(
        list_orders_summary.contains("guest_email"),
        "staff list orders summary must mention guest_email: {list_orders_summary}"
    );
    let get_order_summary = doc["paths"]["/v1/orders/{id}"]["get"]["summary"]
        .as_str()
        .expect("published staff get order summary");
    assert!(
        get_order_summary.contains("guest_email"),
        "staff get order summary must mention guest_email: {get_order_summary}"
    );
}
