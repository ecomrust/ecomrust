//! OpenAPI 3.1.0 specification endpoint (`/v1/openapi.json`).

use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::health::AppState;

/// Mounts the OpenAPI 3.1.0 JSON route.
pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/v1/openapi.json", get(openapi_spec))
}

async fn openapi_spec() -> Json<Value> {
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "ecomrust kernel API",
            "version": env!("CARGO_PKG_VERSION"),
            "license": {
                "name": "Apache-2.0"
            }
        },
        "paths": {
            "/health": { "get": { "summary": "Public liveness and Postgres readiness probe" } },
            "/v1/openapi.json": { "get": { "summary": "OpenAPI 3.1.0 specification" } },
            "/v1/session": {
                "post": { "summary": "Authenticate with email and password" },
                "get": { "summary": "Inspect current authenticated staff principal" },
                "delete": { "summary": "Revoke current session" }
            },
            "/v1/vendors": {
                "get": { "summary": "List vendors within caller scope" },
                "post": { "summary": "Create a vendor (HQ only)" }
            },
            "/v1/vendors/{id}": {
                "get": { "summary": "Get vendor by ID within caller scope" }
            },
            "/v1/vendors/{id}/groups": {
                "post": { "summary": "Create a vendor permission group" }
            },
            "/v1/vendors/{id}/employees": {
                "post": { "summary": "Create a vendor-scoped employee" }
            },
            "/v1/warehouses": {
                "post": { "summary": "Create a warehouse" }
            },
            "/v1/warehouses/{id}": {
                "get": { "summary": "Get warehouse by ID within caller scope" }
            },
            "/v1/warehouses/{id}/act": {
                "post": { "summary": "Execute a warehouse-scoped action" }
            },
            "/v1/warehouses/{id}/employees": {
                "post": { "summary": "Create a warehouse-scoped employee" }
            },
            "/v1/users/{id}/roles": {
                "delete": { "summary": "Clear all role grants for a user" }
            },
            "/v1/products": {
                "get": { "summary": "List catalog products" },
                "post": { "summary": "Create a catalog product with size and color variants" }
            },
            "/v1/products/{id}": {
                "get": { "summary": "Get catalog product by ID" }
            },
            "/v1/products/{id}/variants": {
                "get": { "summary": "List variants for a catalog product" }
            },
            "/v1/catalog/warehouses": {
                "get": { "summary": "List catalog warehouses" },
                "post": { "summary": "Create a catalog warehouse" }
            },
            "/v1/inventory/{warehouse_id}/{product_id}": {
                "get": { "summary": "Get inventory level" },
                "put": { "summary": "Set inventory on-hand quantity" }
            },
            "/v1/reservations": {
                "post": { "summary": "Atomically reserve stock" }
            },
            "/v1/reservations/{id}/release": {
                "post": { "summary": "Release an active stock reservation" }
            },
            "/v1/reservations/{id}/commit": {
                "post": { "summary": "Commit an active stock reservation" }
            },
            "/v1/orders": {
                "get": { "summary": "List orders within caller scope" },
                "post": { "summary": "Create an unpaid order with atomic stock reservation and tax lines" }
            },
            "/v1/orders/{id}": {
                "get": { "summary": "Get order by ID within caller scope" }
            },
            "/v1/orders/{id}/authorize": {
                "post": { "summary": "Authorize manual payment (pending -> authorized)" }
            },
            "/v1/orders/{id}/capture": {
                "post": { "summary": "Capture authorized manual payment (authorized -> paid)" }
            },
            "/v1/orders/{id}/pay": {
                "post": { "summary": "Record manual payment (pending|authorized -> paid)" }
            },
            "/v1/orders/{id}/fulfill": {
                "post": { "summary": "Fulfill paid order and commit reservation (paid -> fulfilled)" }
            },
            "/v1/orders/{id}/cancel": {
                "post": { "summary": "Cancel order and release reservation (pending|authorized -> cancelled)" }
            },
            "/v1/outbox": {
                "get": { "summary": "List transactional outbox events" }
            },
            "/v1/audit": {
                "get": { "summary": "List append-only audit events" }
            },
            "/v1/plugins": {
                "get": { "summary": "List installed Wasm plugins" }
            },
            "/v1/plugins/seams": {
                "get": { "summary": "List built-in and active kernel plugin seams" }
            },
            "/v1/plugins/inspect": {
                "post": { "summary": "Inspect plugin manifest, checksum, ABI version, and capabilities" }
            },
            "/v1/plugins/install": {
                "post": { "summary": "Install a capability-consented Wasm plugin" }
            },
            "/v1/plugins/swap": {
                "post": { "summary": "Atomically swap a plugin with rollback on validation failure" }
            },
            "/v1/plugins/{id}": {
                "delete": { "summary": "Remove an installed plugin without restarting the kernel" }
            }
        }
    }))
}
