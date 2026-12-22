//! Integration tests for commerce order FSM, manual payment/tax/fulfillment, outbox, and audit read.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = format!("hq-ord-{}@example.test", Uuid::now_v7().simple());
    let opened = oneshot_bootstrap(
        store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": permissions,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(opened.status, 201);

    let login = oneshot(
        store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204);
    session_cookie(login.set_cookie.as_deref().expect("cookie"))
}

#[tokio::test]
async fn full_api_order_lifecycle_outbox_and_audit() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(
        &store,
        &[
            "catalog.read",
            "catalog.write",
            "inventory.manage",
            "order.read",
            "order.write",
            "audit.read",
        ],
    )
    .await;
    let vendor_id = Uuid::now_v7();

    // Setup product + warehouse + inventory (10 units @ 1000 minor)
    let prod: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/products",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "sku": "SKU-ORDER-001",
                    "title": "Commerce Kernel Tee",
                    "currency": "USD",
                    "price_minor": 1000
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let product_id = prod["id"].as_str().expect("product_id");

    let wh: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/catalog/warehouses",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "code": "WH-MAIN",
                    "name": "Main Warehouse"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let warehouse_id = wh["id"].as_str().expect("warehouse_id");

    let inv_uri = format!("/v1/inventory/{warehouse_id}/{product_id}");
    assert_eq!(
        oneshot(
            &store,
            "PUT",
            &inv_uri,
            Some(&cookie),
            Some(&json!({ "on_hand": 10 }).to_string()),
        )
        .await
        .status,
        200
    );

    // 1. Create order for qty 2 (10% tax -> subtotal 2000, tax 200, total 2200)
    let create = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 2,
                "idempotency_key": "ord-idem-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(create.status, 201);
    let order: Value = serde_json::from_slice(&create.body).expect("json");
    let order_id = order["id"].as_str().expect("order_id");
    assert_eq!(order["state"], "pending");
    assert_eq!(order["subtotal_minor"], 2000);
    assert_eq!(order["tax_minor"], 200);
    assert_eq!(order["total_minor"], 2200);

    // Cannot fulfill before pay (409)
    let early_fulfill = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(&json!({ "fulfillment_ref": "SHIP-001" }).to_string()),
    )
    .await;
    assert_eq!(early_fulfill.status, 409);

    // 2. Pay order (pending -> paid, commits reservation)
    let pay = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/pay"),
        Some(&cookie),
        Some(&json!({ "payment_ref": "MANUAL-PAY-001" }).to_string()),
    )
    .await;
    assert_eq!(pay.status, 200);
    let paid: Value = serde_json::from_slice(&pay.body).expect("json");
    assert_eq!(paid["state"], "paid");
    assert_eq!(paid["payment_ref"], "MANUAL-PAY-001");

    // 3. Fulfill order (paid -> fulfilled)
    let fulfill = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(&json!({ "fulfillment_ref": "MANUAL-SHIP-001" }).to_string()),
    )
    .await;
    assert_eq!(fulfill.status, 200);
    let fulfilled: Value = serde_json::from_slice(&fulfill.body).expect("json");
    assert_eq!(fulfilled["state"], "fulfilled");
    assert_eq!(fulfilled["fulfillment_ref"], "MANUAL-SHIP-001");

    // 4. Create second order for qty 3 and cancel -> stock released back to 8
    let order2_resp = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 3,
                "idempotency_key": "ord-idem-2"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(order2_resp.status, 201);
    let order2: Value = serde_json::from_slice(&order2_resp.body).expect("json");
    let order2_id = order2["id"].as_str().expect("order2_id");

    let cancel = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order2_id}/cancel"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(cancel.status, 200);

    // Inventory should be on_hand = 8, reserved = 0, available = 8
    let final_inv: Value = serde_json::from_slice(
        &oneshot(&store, "GET", &inv_uri, Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    assert_eq!(final_inv["on_hand"], 8);
    assert_eq!(final_inv["reserved"], 0);
    assert_eq!(final_inv["available"], 8);

    // 5. Transactional outbox has order.created, order.paid, order.fulfilled, order.created, order.cancelled
    let outbox: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/outbox", Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    let topics: Vec<&str> = outbox["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter_map(|e| e["topic"].as_str())
        .collect();
    assert_eq!(
        topics,
        vec![
            "order.created",
            "order.paid",
            "order.fulfilled",
            "order.created",
            "order.cancelled"
        ]
    );

    // 6. Audit read returns recorded actions
    let audit: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/audit", Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    assert!(!audit["events"].as_array().expect("audit array").is_empty());
}

#[tokio::test]
async fn authorize_capture_split_tax_lines_and_idempotent_retries() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(
        &store,
        &[
            "catalog.read",
            "catalog.write",
            "inventory.manage",
            "order.read",
            "order.write",
            "audit.read",
        ],
    )
    .await;
    let vendor_id = Uuid::now_v7();

    let prod: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/products",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "sku": "SKU-AUTH-CAP-001",
                    "title": "Split Payment Item",
                    "currency": "INR",
                    "price_minor": 5000
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let product_id = prod["id"].as_str().expect("product_id");

    let wh: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/catalog/warehouses",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "code": "WH-AUTH-1",
                    "name": "Auth Warehouse"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let warehouse_id = wh["id"].as_str().expect("warehouse_id");

    let inv_uri = format!("/v1/inventory/{warehouse_id}/{product_id}");
    assert_eq!(
        oneshot(
            &store,
            "PUT",
            &inv_uri,
            Some(&cookie),
            Some(&json!({ "on_hand": 10 }).to_string()),
        )
        .await
        .status,
        200
    );

    // Create order with custom 18% country-neutral tax rate (1800 bps)
    let create_body = json!({
        "vendor_id": vendor_id,
        "warehouse_id": warehouse_id,
        "product_id": product_id,
        "quantity": 2,
        "idempotency_key": "ord-split-1",
        "tax_bps": 1800
    })
    .to_string();
    let create = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(&create_body),
    )
    .await;
    assert_eq!(create.status, 201);
    let order: Value = serde_json::from_slice(&create.body).expect("json");
    let order_id = order["id"].as_str().expect("order_id");
    assert_eq!(order["state"], "pending");
    assert_eq!(order["subtotal_minor"], 10_000);
    assert_eq!(order["tax_minor"], 1_800);
    assert_eq!(order["total_minor"], 11_800);
    let tax_lines = order["tax_lines"].as_array().expect("tax_lines array");
    assert_eq!(tax_lines.len(), 1);
    assert_eq!(tax_lines[0]["code"], "manual_tax");
    assert_eq!(tax_lines[0]["rate_bps"], 1800);
    assert_eq!(tax_lines[0]["amount_minor"], 1800);

    // Retry create with same idempotency key -> 200 OK, same order, no double reservation
    let create_retry = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(&create_body),
    )
    .await;
    assert_eq!(create_retry.status, 200);
    let retry_order: Value = serde_json::from_slice(&create_retry.body).expect("json");
    assert_eq!(retry_order["id"], order_id);

    // Capture before authorize is rejected (409)
    let premature_capture = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/capture"),
        Some(&cookie),
        Some(&json!({ "idempotency_key": "cap-early" }).to_string()),
    )
    .await;
    assert_eq!(premature_capture.status, 409);

    // Authorize (pending -> authorized)
    let auth_body = json!({
        "payment_ref": "AUTH-REF-001",
        "idempotency_key": "auth-idem-1"
    })
    .to_string();
    let auth = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/authorize"),
        Some(&cookie),
        Some(&auth_body),
    )
    .await;
    assert_eq!(auth.status, 200);
    let authed: Value = serde_json::from_slice(&auth.body).expect("json");
    assert_eq!(authed["state"], "authorized");
    assert_eq!(authed["payment_ref"], "AUTH-REF-001");

    // Retry authorize with same idempotency key -> 200 OK, no duplicate outbox event
    let auth_retry = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/authorize"),
        Some(&cookie),
        Some(&auth_body),
    )
    .await;
    assert_eq!(auth_retry.status, 200);

    // Capture (authorized -> paid)
    let cap_body = json!({
        "payment_ref": "CAP-REF-001",
        "idempotency_key": "cap-idem-1"
    })
    .to_string();
    let cap = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/capture"),
        Some(&cookie),
        Some(&cap_body),
    )
    .await;
    assert_eq!(cap.status, 200);
    let captured: Value = serde_json::from_slice(&cap.body).expect("json");
    assert_eq!(captured["state"], "paid");
    assert_eq!(captured["payment_ref"], "CAP-REF-001");

    // Retry capture with same idempotency key -> 200 OK
    let cap_retry = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/capture"),
        Some(&cookie),
        Some(&cap_body),
    )
    .await;
    assert_eq!(cap_retry.status, 200);

    // Fulfill + idempotent retry
    let ful_body = json!({
        "fulfillment_ref": "SHIP-SPLIT-001",
        "idempotency_key": "ful-idem-1"
    })
    .to_string();
    let ful = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(&ful_body),
    )
    .await;
    assert_eq!(ful.status, 200);
    let ful_retry = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(&ful_body),
    )
    .await;
    assert_eq!(ful_retry.status, 200);

    // Outbox must have exactly 4 events (no duplicates from retries!)
    let outbox: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/outbox", Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    let topics: Vec<&str> = outbox["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|e| e["topic"].as_str())
        .collect();
    assert_eq!(
        topics,
        vec![
            "order.created",
            "order.authorized",
            "order.paid",
            "order.fulfilled"
        ]
    );

    // Cancel from authorized state releases stock back to available
    let order2: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/orders",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "warehouse_id": warehouse_id,
                    "product_id": product_id,
                    "quantity": 3,
                    "idempotency_key": "ord-auth-cancel"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let order2_id = order2["id"].as_str().expect("order2_id");
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{order2_id}/authorize"),
            Some(&cookie),
            Some(&json!({ "payment_ref": "AUTH-TO-CANCEL" }).to_string()),
        )
        .await
        .status,
        200
    );
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{order2_id}/cancel"),
            Some(&cookie),
            None,
        )
        .await
        .status,
        200
    );
    let final_inv: Value = serde_json::from_slice(
        &oneshot(&store, "GET", &inv_uri, Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    assert_eq!(final_inv["on_hand"], 8);
    assert_eq!(final_inv["reserved"], 0);
    assert_eq!(final_inv["available"], 8);
}

#[tokio::test]
async fn order_vendor_rbac_and_input_validation() {
    let (store, _schema) = migrated_store().await;
    let hq = headquarters(
        &store,
        &[
            "catalog.read",
            "catalog.write",
            "inventory.manage",
            "order.read",
            "order.write",
            "vendor.create",
            "vendor_employee.create",
        ],
    )
    .await;

    let va: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/vendors",
            Some(&hq),
            Some(&json!({"name": "Vendor A"}).to_string()),
        )
        .await
        .body,
    )
    .expect("json");
    let vendor_a: Uuid = va["id"].as_str().expect("id").parse().expect("uuid");

    let vb: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/vendors",
            Some(&hq),
            Some(&json!({"name": "Vendor B"}).to_string()),
        )
        .await
        .body,
    )
    .expect("json");
    let vendor_b: Uuid = vb["id"].as_str().expect("id").parse().expect("uuid");

    // Seed vendor_b staff using HQ session
    let staff_b_email = format!("vb-{}@example.test", Uuid::now_v7().simple());
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/vendors/{vendor_b}/employees"),
            Some(&hq),
            Some(
                &json!({
                    "email": staff_b_email,
                    "password": PASSWORD,
                    "scope": "vendor",
                    "permissions": ["order.read", "order.write"],
                })
                .to_string(),
            ),
        )
        .await
        .status,
        201
    );
    let login_b = oneshot(
        &store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({ "email": staff_b_email, "password": PASSWORD }).to_string()),
    )
    .await;
    assert_eq!(login_b.status, 204);
    let cookie_b = session_cookie(login_b.set_cookie.as_deref().expect("cookie"));

    // Setup product + warehouse + order under vendor_a
    let prod: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/products",
            Some(&hq),
            Some(
                &json!({
                    "vendor_id": vendor_a,
                    "sku": "SKU-RBAC-ORD",
                    "title": "Vendor A Item",
                    "currency": "USD",
                    "price_minor": 1000
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let product_id = prod["id"].as_str().expect("product_id");

    let wh: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/catalog/warehouses",
            Some(&hq),
            Some(
                &json!({
                    "vendor_id": vendor_a,
                    "code": "WH-VA-1",
                    "name": "Vendor A WH"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let warehouse_id = wh["id"].as_str().expect("warehouse_id");

    assert_eq!(
        oneshot(
            &store,
            "PUT",
            &format!("/v1/inventory/{warehouse_id}/{product_id}"),
            Some(&hq),
            Some(&json!({ "on_hand": 5 }).to_string()),
        )
        .await
        .status,
        200
    );

    // Unknown field rejected (422)
    let unknown_field = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&hq),
        Some(
            &json!({
                "vendor_id": vendor_a,
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "ord-unk",
                "unexpected": true
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(unknown_field.status, 422);

    let order: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/orders",
            Some(&hq),
            Some(
                &json!({
                    "vendor_id": vendor_a,
                    "warehouse_id": warehouse_id,
                    "product_id": product_id,
                    "quantity": 1,
                    "idempotency_key": "ord-rbac-1"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let order_id = order["id"].as_str().expect("order_id");

    // Empty payment_ref rejected (400)
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{order_id}/authorize"),
            Some(&hq),
            Some(&json!({ "payment_ref": "   " }).to_string()),
        )
        .await
        .status,
        400
    );

    // Vendor B staff cannot read or authorize Vendor A's order (403)
    assert_eq!(
        oneshot(
            &store,
            "GET",
            &format!("/v1/orders/{order_id}"),
            Some(&cookie_b),
            None
        )
        .await
        .status,
        403
    );
    assert_eq!(
        oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{order_id}/authorize"),
            Some(&cookie_b),
            Some(&json!({ "payment_ref": "HIJACK" }).to_string()),
        )
        .await
        .status,
        403
    );
}
