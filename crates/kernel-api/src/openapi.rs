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
    let mut doc = json!({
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
                "get": { "summary": "List orders within caller scope. Includes guest_email on guest-checkout orders." },
                "post": { "summary": "Create an unpaid order with atomic stock reservation and tax lines" }
            },
            "/v1/orders/{id}": {
                "get": { "summary": "Get order by ID within caller scope. Includes guest_email on guest-checkout orders." }
            },
            "/v1/orders/{id}/authorize": {
                "post": { "summary": "Authorize payment (pending -> authorized). An installed payment plugin is called first; with no payment plugin the manual payment_ref is stored." }
            },
            "/v1/orders/{id}/capture": {
                "post": { "summary": "Capture authorized payment (authorized -> paid). An installed payment plugin is called first." }
            },
            "/v1/orders/{id}/pay": {
                "post": { "summary": "Record payment (pending|authorized -> paid). An installed payment plugin captures first; with no payment plugin the manual payment_ref is required." }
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
    });
    if let Some(paths) = doc["paths"].as_object_mut() {
        for extra in [
            plugin_config_paths(),
            product_media_paths(),
            store_paths(),
            guest_checkout_paths(),
            order_draft_paths(),
            promotion_paths(),
            fulfillment_paths(),
            webhook_paths(),
            payment_paths(),
        ] {
            if let Value::Object(map) = extra {
                paths.extend(map);
            }
        }
    }
    Json(doc)
}

/// Draft order paths. Built apart from the main document so the `json!` macro
/// stays within its recursion limit.
fn order_draft_paths() -> Value {
    json!({
            "/v1/order-drafts": {
                "post": { "summary": "Create an empty draft order (state draft). Reserves no stock. A repeated idempotency_key returns the existing draft (200). Requires order.write on the vendor." }
            },
            "/v1/order-drafts/{id}": {
                "get": { "summary": "Get a draft with its lines. Returns 404 for orders that are not drafts." },
                "put": { "summary": "Replace all draft lines and recompute totals using current prices. Clears shipping when the chosen quote currency no longer matches the order. Rejects empty lines (400), another vendor's product, variant, or warehouse (422), and mixed currencies (422). Reserves no stock. Returns 409 if the order is not a draft." }
            },
            "/v1/order-drafts/{id}/place": {
                "post": { "summary": "Place a draft: snapshot prices, reserve stock per line in one transaction, and move the order to pending. Requires an idempotency_key; a repeat with the same key returns the placed order (200). Returns 422 for a draft with no lines and 409 when stock is insufficient (nothing is reserved)." }
            },
            "/v1/order-drafts/{id}/cancel": {
                "post": { "summary": "Cancel a draft (draft -> cancelled). Draft lines hold no stock, so nothing is released. Returns 409 if the order is not a draft." }
            }
    })
}

/// Fulfillment paths. Built apart from the main document so the `json!` macro
/// stays within its recursion limit.
fn fulfillment_paths() -> Value {
    json!({
            "/v1/orders/{id}/fulfill": {
                "post": { "summary": "Fulfill paid order: the paid order is fulfilled and every still-open line is closed" }
            },
            "/v1/orders/{id}/fulfillments": {
                "post": { "summary": "Fulfill the named order lines on a paid order. Body requires fulfillment_ref, line_ids, and idempotency_key. Requires order.write; warehouse staff may fulfill only lines in their warehouse binding." }
            },
            "/v1/orders/{id}/returns": {
                "post": { "summary": "Return one paid or fulfilled order line and restock it. Optional refund_minor is recorded by the kernel. A recorded refund calls an installed payment plugin. With no payment plugin the kernel records the refund without a processor. A refund above the remaining captured amount is rejected." }
            }
    })
}

/// Promotion and shipping-quote paths. Built apart from the main document so the
/// `json!` macro stays within its recursion limit.
fn promotion_paths() -> Value {
    json!({
            "/v1/promotions": {
                "post": { "summary": "Create a vendor-scoped promotion. Code is trimmed and uppercased. Kind is fixed or percent_bps. Requires catalog.write on the vendor." }
            },
            "/v1/shipping-rates": {
                "post": { "summary": "Create a kernel-held shipping rate. Method code and currency are trimmed and uppercased. Amount is integer minor units and may be zero. Requires catalog.write on the vendor." }
            },
            "/v1/orders/{id}/promotion": {
                "post": { "summary": "Apply one active promotion to a draft or pending order. A new code replaces the previous promotion. Tax stays on the pre-discount subtotal. Requires order.write on the stored vendor." }
            },
            "/v1/orders/{id}/shipping-quote": {
                "post": { "summary": "Quote shipping from a kernel-held rate. The amount comes from the stored active rate and must match the order currency. A new quote replaces the chosen quote and keeps history. Requires order.write on the stored vendor." }
            }
    })
}

/// Product media paths. Built apart from the main document so the `json!` macro
/// stays within its recursion limit.
fn plugin_config_paths() -> Value {
    json!({
        "/v1/plugins/{id}/config": {
            "get": { "summary": "Read stored configuration for an installed ABI v2 plugin" },
            "put": { "summary": "Validate via plugin and store configuration for an installed ABI v2 plugin" }
        }
    })
}

fn product_media_paths() -> Value {
    json!({
            "/v1/products/{id}/media": {
                "post": {
                    "summary": "Attach product media (raw bytes, base64 JSON, or metadata-only JSON). Requires catalog.write on the product vendor. Metadata rows store content_type, byte_size, and a lowercase SHA-256 checksum. Price and inventory are not changed. Optional Idempotency-Key header or idempotency_key field returns the existing row (200) on repeat.",
                    "requestBody": {
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["content_type"],
                                    "properties": {
                                        "content_type": { "type": "string" },
                                        "content_base64": { "type": "string", "description": "Bytes to store. Omit for metadata-only attach." },
                                        "storage_key": { "type": "string", "description": "Relative key of bytes already stored (metadata-only attach)." },
                                        "checksum": { "type": "string", "description": "Lowercase SHA-256 hex (metadata-only attach)." },
                                        "byte_size": { "type": "integer", "description": "Exact byte length (metadata-only attach)." },
                                        "idempotency_key": { "type": "string", "description": "Optional client idempotency key; repeat returns 200 with existing row." }
                                    },
                                    "additionalProperties": false
                                }
                            },
                            "*/*": { "schema": { "type": "string", "format": "binary", "description": "Raw media bytes. Any non-JSON Content-Type sets content_type." } }
                        }
                    },
                    "responses": {
                        "201": { "description": "Media metadata created" },
                        "400": { "description": "Invalid content type, storage key, checksum, or body" },
                        "403": { "description": "Caller lacks catalog.write on the product vendor" },
                        "404": { "description": "Product not found" },
                        "413": { "description": "Body exceeds the 2 MiB limit" },
                        "422": { "description": "Stored bytes do not match checksum or byte_size" },
                        "503": { "description": "Media storage is not configured" }
                    }
                },
                "get": {
                    "summary": "List media metadata for a product. Requires catalog.read on the product vendor. An empty list is returned when the product has no media."
                }
            },
            "/v1/products/{id}/media/{media_id}": {
                "get": {
                    "summary": "Get one media metadata row. Requires catalog.read on the product vendor. A media id that belongs to another product returns 404."
                }
            },
            "/v1/products/{id}/media/{media_id}/content": {
                "get": {
                    "summary": "Download the stored media bytes. Requires catalog.read on the product vendor. Returns the stored Content-Type with X-Content-Type-Options nosniff. A missing file returns 404.",
                    "responses": {
                        "200": {
                            "description": "Stored media bytes",
                            "content": { "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } }
                        },
                        "404": { "description": "Media not found, or its bytes are missing" }
                    }
                }
            }
    })
}

/// Public store paths. Built apart from the main document so the `json!` macro
/// stays within its recursion limit.
fn store_paths() -> Value {
    json!({
            "/v1/store/products": {
                "get": {
                    "summary": "List and search active products across vendors. This read needs no staff session. Only active products are returned. Public JSON omits sku and active. Supports optional q, currency, min_price, max_price, sort (title, price_asc, price_desc), limit (1..=100), and offset query parameters.",
                    "parameters": [
                        { "name": "q", "in": "query", "required": false, "schema": { "type": "string", "maxLength": 120 } },
                        { "name": "currency", "in": "query", "required": false, "schema": { "type": "string", "minLength": 3, "maxLength": 3 } },
                        { "name": "min_price", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } },
                        { "name": "max_price", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } },
                        { "name": "sort", "in": "query", "required": false, "schema": { "type": "string", "enum": ["title", "price_asc", "price_desc"] } },
                        { "name": "limit", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 100 } },
                        { "name": "offset", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } }
                    ]
                }
            },
            "/v1/store/products/{id}": {
                "get": {
                    "summary": "Get one active product and its public variants. This read needs no staff session. Only active products are returned. Public JSON omits sku and active. An inactive or missing product returns 404."
                }
            },
            "/v1/store/products/{id}/media": {
                "get": {
                    "summary": "List public media for an active product. This read needs no staff session. Public JSON omits storage_key and checksum. An inactive or missing product returns 404."
                }
            },
            "/v1/store/products/{id}/media/{media_id}/content": {
                "get": {
                    "summary": "Download stored media bytes for an active product. This read needs no staff session. The response uses the stored content type and nosniff. A missing file returns 404."
                }
            }
    })
}

/// Public guest checkout and confirmation paths. Built apart from the main document so the
/// `json!` macro stays within its recursion limit.
fn guest_checkout_paths() -> Value {
    json!({
        "/v1/store/checkout": {
            "post": {
                "summary": "Place a guest checkout order for one vendor cart. This call needs no staff session. Body requires email, idempotency_key, and lines (product_id, quantity, optional variant_id). The kernel chooses the covering vendor warehouse. Returns 201 on create, 200 on repeat with matching email, 409 on insufficient stock or foreign key, and 422 on mixed vendor or currency.",
                "requestBody": {
                    "content": {
                        "application/json": {
                            "schema": {
                                "type": "object",
                                "required": ["email", "idempotency_key", "lines"],
                                "properties": {
                                    "email": { "type": "string" },
                                    "idempotency_key": { "type": "string" },
                                    "ship_to_state_code": { "type": "string" },
                                    "lines": {
                                        "type": "array",
                                        "items": {
                                            "type": "object",
                                            "required": ["product_id", "quantity"],
                                            "properties": {
                                                "product_id": { "type": "string", "format": "uuid" },
                                                "variant_id": { "type": "string", "format": "uuid" },
                                                "quantity": { "type": "integer" }
                                            },
                                            "additionalProperties": false
                                        }
                                    }
                                },
                                "additionalProperties": false
                            }
                        }
                    }
                }
            }
        },
        "/v1/store/payment-methods": {
            "get": {
                "summary": "Read public payment method availability (for example whether Razorpay test mode is active). Exposes zero secrets."
            }
        },
        "/v1/store/orders/{id}": {
            "get": {
                "summary": "Read a placed guest order confirmation. This read needs no staff session. Send the shopper email in the x-ecom-guest-email header; a missing or mismatched email, staff order, or unknown id returns 404."
            }
        },
        "/v1/store/orders/{id}/payment/razorpay": {
            "post": {
                "summary": "Create or idempotently return a Razorpay test-mode order for a pending INR guest order. Requires x-ecom-guest-email matching the order, the installed razorpay payment plugin with http_outbound consent, and RAZORPAY_* test-mode env config."
            }
        },
        "/v1/store/orders/{id}/payment/razorpay/confirm": {
            "post": {
                "summary": "Verify a Razorpay checkout signature, cross-check the captured payment amount and currency against the order, and finalize the order as paid atomically."
            }
        }
    })
}

fn webhook_paths() -> Value {
    json!({
        "/v1/webhooks": {
            "get": { "summary": "List headquarters webhook endpoints without the signing secret" },
            "post": { "summary": "Register a headquarters webhook endpoint and return the signing secret once" }
        },
        "/v1/webhooks/{id}/disable": {
            "post": { "summary": "Disable a headquarters webhook endpoint" }
        },
        "/v1/webhooks/razorpay": {
            "post": { "summary": "Inbound Razorpay webhook endpoint. Verifies X-Razorpay-Signature over the raw request body in constant time and deduplicates events by X-Razorpay-Event-Id." }
        }
    })
}

fn payment_paths() -> Value {
    json!({
        "/v1/payments/sandbox": {
            "put": { "summary": "Store the sandbox processor origin. Headquarters order.write is required. An installed payment plugin is then called for authorize, capture, and recorded refunds. Tests use a local fake." }
        }
    })
}
