//! OpenAPI 3.1.0 specification endpoint (`GET /v1/openapi.json`).

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

use crate::AppState;

/// Mounts the OpenAPI specification route.
pub fn router() -> Router<AppState> {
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
            "/health/live": { "get": { "summary": "Liveness probe" } },
            "/health/ready": { "get": { "summary": "Readiness probe" } },
            "/v1/openapi.json": { "get": { "summary": "OpenAPI 3.1.0 specification" } },
            "/v1/auth/login": { "post": { "summary": "Authenticate with email and password" } },
            "/v1/auth/logout": { "post": { "summary": "Revoke current session" } },
            "/v1/auth/me": { "get": { "summary": "Inspect current authenticated principal" } },
            "/v1/products": {
                "get": { "summary": "List catalog products" },
                "post": { "summary": "Create a catalog product" }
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
                "get": { "summary": "List orders" },
                "post": { "summary": "Create an order with atomic stock reservation and manual tax" }
            },
            "/v1/orders/{id}": {
                "get": { "summary": "Get order by ID" }
            },
            "/v1/orders/{id}/pay": {
                "post": { "summary": "Record manual payment capture (pending -> paid)" }
            },
            "/v1/orders/{id}/fulfill": {
                "post": { "summary": "Fulfill paid order and commit reservation (paid -> fulfilled)" }
            },
            "/v1/orders/{id}/cancel": {
                "post": { "summary": "Cancel order and release reservation (pending|paid -> cancelled)" }
            },
            "/v1/outbox": {
                "get": { "summary": "List transactional outbox events" }
            },
            "/v1/audit": {
                "get": { "summary": "List append-only audit events" }
            },
            "/v1/plugins": {
                "get": { "summary": "List installed Wasm plugins" }
            }
        }
    }))
}
