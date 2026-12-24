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
    let fulfilled_order: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/orders/{order_id}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    assert!(
        fulfilled_order["lines"]
            .as_array()
            .expect("lines")
            .iter()
            .all(|line| line["fulfillment_state"] == "fulfilled"),
        "compatibility fulfill closes every line"
    );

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

/// Creates a fake product, a fake warehouse, and inventory for one test schema.
/// Returns `(product_id, warehouse_id)` as strings, the shape the JSON uses.
async fn seed_catalog(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    sku: &str,
    on_hand: i64,
) -> (String, String) {
    let prod: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/products",
            Some(cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "sku": sku,
                    "title": "Fake line product",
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
    let product_id = prod["id"].as_str().expect("product_id").to_owned();

    let wh: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/catalog/warehouses",
            Some(cookie),
            Some(
                &json!({
                    "vendor_id": vendor_id,
                    "code": format!("WH-{sku}"),
                    "name": "Fake line warehouse"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let warehouse_id = wh["id"].as_str().expect("warehouse_id").to_owned();

    let inv_uri = format!("/v1/inventory/{warehouse_id}/{product_id}");
    assert_eq!(
        oneshot(
            store,
            "PUT",
            &inv_uri,
            Some(cookie),
            Some(&json!({ "on_hand": on_hand }).to_string()),
        )
        .await
        .status,
        200
    );
    (product_id, warehouse_id)
}

#[tokio::test]
async fn compat_create_persists_one_order_line_and_returns_it() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(
        &store,
        &[
            "catalog.read",
            "catalog.write",
            "inventory.manage",
            "order.read",
            "order.write",
        ],
    )
    .await;
    let vendor_id = Uuid::now_v7();
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor_id, "SKU-LINE-001", 10).await;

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
                "idempotency_key": "line-idem-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(create.status, 201);
    let order: Value = serde_json::from_slice(&create.body).expect("json");
    let order_id_text = order["id"].as_str().expect("order_id").to_owned();
    assert_eq!(order["state"], "pending");
    assert_eq!(order["warehouse_id"], warehouse_id.as_str());
    assert_eq!(order["product_id"], product_id.as_str());
    assert_eq!(order["quantity"], 2);
    let reservation_text = order["reservation_id"].as_str().expect("reservation_id");

    // The create response carries the single line that was written with the order.
    let created_lines = order["lines"].as_array().expect("create lines");
    assert_eq!(created_lines.len(), 1);
    assert_eq!(created_lines[0]["product_id"], product_id.as_str());
    assert_eq!(created_lines[0]["warehouse_id"], warehouse_id.as_str());
    assert_eq!(created_lines[0]["quantity"], 2);
    assert_eq!(created_lines[0]["unit_price_minor"], 1000);
    assert_eq!(created_lines[0]["line_subtotal_minor"], 2000);
    assert_eq!(created_lines[0]["reservation_id"], reservation_text);

    // GET returns the same line and keeps the one-line scalars populated.
    let get = oneshot(
        &store,
        "GET",
        &format!("/v1/orders/{order_id_text}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(get.status, 200);
    let fetched: Value = serde_json::from_slice(&get.body).expect("json");
    assert_eq!(fetched["quantity"], 2);
    assert_eq!(fetched["warehouse_id"], warehouse_id.as_str());
    assert_eq!(fetched["product_id"], product_id.as_str());
    assert_eq!(fetched["reservation_id"], reservation_text);
    let fetched_lines = fetched["lines"].as_array().expect("get lines");
    assert_eq!(
        fetched_lines.len(),
        1,
        "one-line order must expose exactly one line"
    );
    assert_eq!(fetched_lines[0]["reservation_id"], reservation_text);

    // Storage holds exactly one row for the order.
    let order_uuid: Uuid = order_id_text.parse().expect("uuid");
    let mut tx = storage_contract::StoragePort::begin(&store)
        .await
        .expect("begin");
    let stored = <storage_postgres::PgTx as storage_contract::OrderOutboxPort>::list_order_lines(
        &mut tx, order_uuid,
    )
    .await
    .expect("list lines");
    assert_eq!(
        stored.len(),
        1,
        "compatibility create must write exactly one line"
    );
    assert_eq!(stored[0].quantity, 2);
    assert_eq!(stored[0].line_subtotal_minor, 2000);
    storage_contract::StorageTx::rollback(tx)
        .await
        .expect("rollback");
}

#[tokio::test]
async fn compat_pay_commits_and_cancel_releases_only_their_own_line_reservation() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(
        &store,
        &[
            "catalog.read",
            "catalog.write",
            "inventory.manage",
            "order.read",
            "order.write",
        ],
    )
    .await;
    let vendor_id = Uuid::now_v7();
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor_id, "SKU-LINE-002", 10).await;
    let inv_uri = format!("/v1/inventory/{warehouse_id}/{product_id}");

    let place = |key: &'static str, quantity: i64| {
        json!({
            "vendor_id": vendor_id,
            "warehouse_id": warehouse_id,
            "product_id": product_id,
            "quantity": quantity,
            "idempotency_key": key
        })
        .to_string()
    };

    let first = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(&place("line-pay-a", 2)),
    )
    .await;
    assert_eq!(first.status, 201);
    let first: Value = serde_json::from_slice(&first.body).expect("json");
    let first_id = first["id"].as_str().expect("first id").to_owned();

    let second = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(&place("line-cancel-b", 3)),
    )
    .await;
    assert_eq!(second.status, 201);
    let second: Value = serde_json::from_slice(&second.body).expect("json");
    let second_id = second["id"].as_str().expect("second id").to_owned();

    let reserved_both: Value = serde_json::from_slice(
        &oneshot(&store, "GET", &inv_uri, Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    assert_eq!(
        reserved_both["reserved"], 5,
        "both orders hold their line reservation"
    );

    let paid = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{first_id}/pay"),
        Some(&cookie),
        Some(&json!({"payment_ref": "pay-line-a"}).to_string()),
    )
    .await;
    assert_eq!(paid.status, 200);

    let after_pay: Value = serde_json::from_slice(
        &oneshot(&store, "GET", &inv_uri, Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    assert_eq!(after_pay["on_hand"], 8, "pay deducts only the paid line");
    assert_eq!(
        after_pay["reserved"], 3,
        "pay leaves the other reservation held"
    );

    let cancelled = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{second_id}/cancel"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(cancelled.status, 200);

    let after_cancel: Value = serde_json::from_slice(
        &oneshot(&store, "GET", &inv_uri, Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    assert_eq!(after_cancel["on_hand"], 8, "cancel never touches on_hand");
    assert_eq!(
        after_cancel["reserved"], 0,
        "cancel releases only the cancelled line"
    );
}

// ---------------------------------------------------------------------------
// Draft orders: create, replace, place, cancel
// ---------------------------------------------------------------------------

const DRAFT_PERMISSIONS: &[&str] = &[
    "catalog.read",
    "catalog.write",
    "inventory.manage",
    "order.read",
    "order.write",
    "vendor.create",
    "vendor_employee.create",
];

/// Creates a vendor through HQ and returns its id.
async fn create_vendor(store: &storage_postgres::PgStore, hq: &str, name: &str) -> Uuid {
    let created: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/vendors",
            Some(hq),
            Some(&json!({"name": name}).to_string()),
        )
        .await
        .body,
    )
    .expect("json");
    created["id"]
        .as_str()
        .expect("vendor id")
        .parse()
        .expect("uuid")
}

/// Creates a warehouse-scoped staff member through HQ and returns a session cookie.
async fn warehouse_staff_cookie(
    store: &storage_postgres::PgStore,
    hq: &str,
    warehouse_id: &str,
    permissions: &[&str],
) -> String {
    let address = format!("wh-ord-{}@example.test", Uuid::now_v7().simple());
    let created = oneshot(
        store,
        "POST",
        &format!("/v1/warehouses/{warehouse_id}/employees"),
        Some(hq),
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "permissions": permissions,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201, "warehouse staff must be created");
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

/// Creates a vendor-scoped staff member through HQ and returns a session cookie.
async fn vendor_staff_cookie(
    store: &storage_postgres::PgStore,
    hq: &str,
    vendor_id: Uuid,
    permissions: &[&str],
) -> String {
    let address = format!("vs-ord-{}@example.test", Uuid::now_v7().simple());
    let created = oneshot(
        store,
        "POST",
        &format!("/v1/vendors/{vendor_id}/employees"),
        Some(hq),
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "vendor",
                "permissions": permissions,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201, "vendor staff must be created");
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

/// Reads `(on_hand, reserved, available)` for one warehouse and product.
async fn stock_levels(
    store: &storage_postgres::PgStore,
    cookie: &str,
    warehouse_id: &str,
    product_id: &str,
) -> (i64, i64, i64) {
    let level: Value = serde_json::from_slice(
        &oneshot(
            store,
            "GET",
            &format!("/v1/inventory/{warehouse_id}/{product_id}"),
            Some(cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    (
        level["on_hand"].as_i64().expect("on_hand"),
        level["reserved"].as_i64().expect("reserved"),
        level["available"].as_i64().expect("available"),
    )
}

async fn create_draft(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    key: &str,
) -> Value {
    let created = oneshot(
        store,
        "POST",
        "/v1/order-drafts",
        Some(cookie),
        Some(&json!({"vendor_id": vendor_id, "idempotency_key": key}).to_string()),
    )
    .await;
    assert_eq!(created.status, 201, "draft create must succeed");
    serde_json::from_slice(&created.body).expect("json")
}

async fn put_lines(
    store: &storage_postgres::PgStore,
    cookie: &str,
    draft_id: &str,
    lines: Value,
) -> common::Call {
    oneshot(
        store,
        "PUT",
        &format!("/v1/order-drafts/{draft_id}"),
        Some(cookie),
        Some(&json!({ "lines": lines }).to_string()),
    )
    .await
}

async fn place_draft(
    store: &storage_postgres::PgStore,
    cookie: &str,
    draft_id: &str,
    key: &str,
) -> common::Call {
    oneshot(
        store,
        "POST",
        &format!("/v1/order-drafts/{draft_id}/place"),
        Some(cookie),
        Some(&json!({ "idempotency_key": key }).to_string()),
    )
    .await
}

#[tokio::test]
async fn draft_create_is_idempotent_defaults_tax_and_reserves_nothing() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Draft Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-DRAFT-001", 5).await;

    let first = create_draft(&store, &cookie, vendor, "draft-key-1").await;
    assert_eq!(first["state"], "draft");
    assert_eq!(first["tax_bps"], 1000, "tax_bps defaults to 1000 at create");
    assert_eq!(first["lines"], json!([]));

    let retry = oneshot(
        &store,
        "POST",
        "/v1/order-drafts",
        Some(&cookie),
        Some(&json!({"vendor_id": vendor, "idempotency_key": "draft-key-1"}).to_string()),
    )
    .await;
    assert_eq!(
        retry.status, 200,
        "a repeated key returns the existing draft"
    );
    let retried: Value = serde_json::from_slice(&retry.body).expect("json");
    assert_eq!(retried["id"], first["id"]);

    let race_body = json!({"vendor_id": vendor, "idempotency_key": "draft-race-1"}).to_string();
    let (left, right) = tokio::join!(
        oneshot(
            &store,
            "POST",
            "/v1/order-drafts",
            Some(&cookie),
            Some(&race_body)
        ),
        oneshot(
            &store,
            "POST",
            "/v1/order-drafts",
            Some(&cookie),
            Some(&race_body)
        ),
    );
    let mut statuses = [left.status, right.status];
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [200, 201],
        "one create wins and the other returns the same draft"
    );
    let left: Value = serde_json::from_slice(&left.body).expect("json");
    let right: Value = serde_json::from_slice(&right.body).expect("json");
    assert_eq!(
        left["id"], right["id"],
        "concurrent creates leave one draft"
    );

    let explicit: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/order-drafts",
            Some(&cookie),
            Some(
                &json!({"vendor_id": vendor, "idempotency_key": "draft-key-2", "tax_bps": 500})
                    .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    assert_eq!(explicit["tax_bps"], 500);

    let (_, reserved, _) = stock_levels(&store, &cookie, &warehouse_id, &product_id).await;
    assert_eq!(reserved, 0, "draft create must not reserve stock");
}

#[tokio::test]
async fn draft_replace_keeps_duplicate_lines_rejects_empty_and_reserves_nothing() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Replace Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-DRAFT-002", 10).await;
    let draft = create_draft(&store, &cookie, vendor, "draft-replace-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");

    let empty = put_lines(&store, &cookie, draft_id, json!([])).await;
    assert_eq!(empty.status, 400, "an empty line set is rejected");

    let no_lines = place_draft(&store, &cookie, draft_id, "place-empty-1").await;
    assert_eq!(
        no_lines.status, 422,
        "a draft with no lines cannot be placed"
    );

    let duplicate_lines = json!([
        {"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 2},
        {"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 3}
    ]);
    let replaced = put_lines(&store, &cookie, draft_id, duplicate_lines).await;
    assert_eq!(replaced.status, 200);
    let body: Value = serde_json::from_slice(&replaced.body).expect("json");
    assert_eq!(body["state"], "draft");
    assert_eq!(body["currency"], "USD");
    assert_eq!(body["subtotal_minor"], 5000);
    assert_eq!(body["tax_minor"], 500);
    assert_eq!(body["total_minor"], 5500);
    assert_eq!(
        body["lines"].as_array().expect("lines").len(),
        2,
        "duplicate lines stay separate"
    );

    let fetched: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/order-drafts/{draft_id}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    let lines = fetched["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 2);
    let ids: Vec<&str> = lines
        .iter()
        .map(|l| l["id"].as_str().expect("line id"))
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted, "lines come back in stable line-id order");
    assert!(lines.iter().all(|l| l["reservation_id"].is_null()));
    assert!(
        fetched["reservation_id"].is_null(),
        "a draft has no legacy reservation"
    );

    let (_, reserved, _) = stock_levels(&store, &cookie, &warehouse_id, &product_id).await;
    assert_eq!(reserved, 0, "replace must not reserve stock");
}

#[tokio::test]
async fn draft_replace_rejects_other_vendor_product_or_warehouse_and_keeps_lines() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor_a = create_vendor(&store, &cookie, "Vendor A").await;
    let vendor_b = create_vendor(&store, &cookie, "Vendor B").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor_a, "SKU-VA-001", 5).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor_b, "SKU-VB-001", 5).await;
    let draft = create_draft(&store, &cookie, vendor_a, "draft-vendor-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");

    let baseline = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([{"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1}]),
    )
    .await;
    assert_eq!(baseline.status, 200);

    let foreign_product = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([{"product_id": product_b, "warehouse_id": warehouse_a, "quantity": 1}]),
    )
    .await;
    assert_eq!(
        foreign_product.status, 422,
        "another vendor's product is rejected"
    );

    let foreign_warehouse = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([{"product_id": product_a, "warehouse_id": warehouse_b, "quantity": 1}]),
    )
    .await;
    assert_eq!(
        foreign_warehouse.status, 422,
        "another vendor's warehouse is rejected"
    );

    let fetched: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/order-drafts/{draft_id}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    let lines = fetched["lines"].as_array().expect("lines");
    assert_eq!(
        lines.len(),
        1,
        "rejected replaces leave the stored lines unchanged"
    );
    assert_eq!(lines[0]["product_id"], product_a.as_str());
    assert_eq!(lines[0]["warehouse_id"], warehouse_a.as_str());
}

#[tokio::test]
async fn draft_routes_deny_other_vendor_staff_and_allow_headquarters() {
    let (store, _schema) = migrated_store().await;
    let hq = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor_a = create_vendor(&store, &hq, "Scoped A").await;
    let vendor_b = create_vendor(&store, &hq, "Scoped B").await;
    let draft = create_draft(&store, &hq, vendor_a, "draft-scope-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");
    let staff_b = vendor_staff_cookie(&store, &hq, vendor_b, &["order.read", "order.write"]).await;

    let get_denied = oneshot(
        &store,
        "GET",
        &format!("/v1/order-drafts/{draft_id}"),
        Some(&staff_b),
        None,
    )
    .await;
    assert_eq!(get_denied.status, 403);

    let put_denied = put_lines(&store, &staff_b, draft_id, json!([])).await;
    assert_eq!(
        put_denied.status, 403,
        "scope is checked before body validation"
    );

    let create_denied = oneshot(
        &store,
        "POST",
        "/v1/order-drafts",
        Some(&staff_b),
        Some(&json!({"vendor_id": vendor_a, "idempotency_key": "draft-scope-2"}).to_string()),
    )
    .await;
    assert_eq!(create_denied.status, 403);

    let place_denied = place_draft(&store, &staff_b, draft_id, "place-scope-1").await;
    assert_eq!(
        place_denied.status, 403,
        "place authorizes against the stored vendor"
    );
    let cancel_denied = oneshot(
        &store,
        "POST",
        &format!("/v1/order-drafts/{draft_id}/cancel"),
        Some(&staff_b),
        None,
    )
    .await;
    assert_eq!(
        cancel_denied.status, 403,
        "cancel authorizes against the stored vendor"
    );

    let hq_get = oneshot(
        &store,
        "GET",
        &format!("/v1/order-drafts/{draft_id}"),
        Some(&hq),
        None,
    )
    .await;
    assert_eq!(hq_get.status, 200, "headquarters acts across vendors");
}

#[tokio::test]
async fn place_reserves_each_line_snapshots_prices_applies_tax_once_and_is_idempotent() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Place Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-PLACE-001", 10).await;
    let draft = create_draft(&store, &cookie, vendor, "draft-place-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");
    let saved = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([
            {"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 2},
            {"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 3}
        ]),
    )
    .await;
    assert_eq!(saved.status, 200);

    let placed = place_draft(&store, &cookie, draft_id, "place-key-1").await;
    assert_eq!(placed.status, 200, "place succeeds");
    let frozen = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 1}]),
    )
    .await;
    assert_eq!(
        frozen.status, 409,
        "lines are frozen once the order is placed"
    );
    let order: Value = serde_json::from_slice(&placed.body).expect("json");
    assert_eq!(order["state"], "pending");
    assert_eq!(order["subtotal_minor"], 5000);
    assert_eq!(order["tax_minor"], 500);
    assert_eq!(order["total_minor"], 5500);
    assert!(
        order["warehouse_id"].is_null(),
        "multi-line orders have null legacy scalars"
    );
    assert!(order["product_id"].is_null());
    assert!(order["quantity"].is_null());
    assert!(order["reservation_id"].is_null());

    let lines = order["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 2);
    assert!(
        lines.iter().all(|l| l["reservation_id"].is_string()),
        "each line holds a reservation"
    );
    assert!(
        lines.iter().all(|l| l["unit_price_minor"] == 1000),
        "price snapshot from the product"
    );

    let (_, reserved, _) = stock_levels(&store, &cookie, &warehouse_id, &product_id).await;
    assert_eq!(reserved, 5, "one reservation per line, quantities summed");

    let again = place_draft(&store, &cookie, draft_id, "place-key-1").await;
    assert_eq!(
        again.status, 200,
        "a repeated place key returns the placed order"
    );
    let again: Value = serde_json::from_slice(&again.body).expect("json");
    assert_eq!(again["id"], order["id"]);
    let (_, reserved_after_retry, _) =
        stock_levels(&store, &cookie, &warehouse_id, &product_id).await;
    assert_eq!(
        reserved_after_retry, 5,
        "a repeated place does not reserve twice"
    );
}

#[tokio::test]
async fn one_line_placed_draft_keeps_legacy_scalars_populated() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Single Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-SINGLE-001", 4).await;
    let draft = create_draft(&store, &cookie, vendor, "draft-single-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");
    assert_eq!(
        put_lines(
            &store,
            &cookie,
            draft_id,
            json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 2}]),
        )
        .await
        .status,
        200
    );

    let placed = place_draft(&store, &cookie, draft_id, "place-single-1").await;
    assert_eq!(placed.status, 200);
    let order: Value = serde_json::from_slice(&placed.body).expect("json");
    assert_eq!(order["warehouse_id"], warehouse_id.as_str());
    assert_eq!(order["product_id"], product_id.as_str());
    assert_eq!(order["quantity"], 2);
    assert_eq!(order["reservation_id"], order["lines"][0]["reservation_id"]);
    assert!(order["reservation_id"].is_string());
}

#[tokio::test]
async fn place_rolls_back_every_reservation_when_one_line_is_insufficient() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Rollback Vendor").await;
    let (p1, w1) = seed_catalog(&store, &cookie, vendor, "SKU-RB-001", 2).await;
    let (p2, w2) = seed_catalog(&store, &cookie, vendor, "SKU-RB-002", 1).await;
    let draft = create_draft(&store, &cookie, vendor, "draft-rollback-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");
    assert_eq!(
        put_lines(
            &store,
            &cookie,
            draft_id,
            json!([
                {"product_id": p1, "warehouse_id": w1, "quantity": 2},
                {"product_id": p2, "warehouse_id": w2, "quantity": 5}
            ]),
        )
        .await
        .status,
        200
    );

    let placed = place_draft(&store, &cookie, draft_id, "place-rollback-1").await;
    assert_eq!(
        placed.status, 409,
        "insufficient stock on any line fails place"
    );

    let (_, reserved_p1, _) = stock_levels(&store, &cookie, &w1, &p1).await;
    let (_, reserved_p2, _) = stock_levels(&store, &cookie, &w2, &p2).await;
    assert_eq!(reserved_p1, 0, "the first line's reservation rolled back");
    assert_eq!(reserved_p2, 0);

    let fetched: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/order-drafts/{draft_id}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    assert_eq!(fetched["state"], "draft", "the draft stays a draft");
}

#[tokio::test]
async fn place_uses_variant_price_when_present_and_product_price_otherwise() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Variant Vendor").await;

    let product: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/products",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor,
                    "sku": "SKU-VAR-001",
                    "title": "Fake variant product",
                    "currency": "usd",
                    "price_minor": 1000,
                    "variants": [
                        { "sku": "SKU-VAR-001-M", "size": "M", "color": "Indigo" },
                        { "sku": "SKU-VAR-001-L", "size": "L", "color": "Black", "price_minor": 1500 }
                    ]
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let product_id = product["id"].as_str().expect("product id").to_owned();
    let medium_id = product["variants"][0]["id"]
        .as_str()
        .expect("variant M id")
        .to_owned();
    let large_id = product["variants"][1]["id"]
        .as_str()
        .expect("variant L id")
        .to_owned();
    let (wh_id, _) = {
        let wh: Value = serde_json::from_slice(
            &oneshot(
                &store,
                "POST",
                "/v1/catalog/warehouses",
                Some(&cookie),
                Some(
                    &json!({"vendor_id": vendor, "code": "WH-VAR", "name": "Variant warehouse"})
                        .to_string(),
                ),
            )
            .await
            .body,
        )
        .expect("json");
        (wh["id"].as_str().expect("wh").to_owned(), ())
    };
    assert_eq!(
        oneshot(
            &store,
            "PUT",
            &format!("/v1/inventory/{wh_id}/{product_id}"),
            Some(&cookie),
            Some(&json!({"on_hand": 10}).to_string()),
        )
        .await
        .status,
        200
    );

    let draft = create_draft(&store, &cookie, vendor, "draft-variant-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");
    assert_eq!(
        put_lines(
            &store,
            &cookie,
            draft_id,
            json!([
                {"product_id": product_id, "variant_id": large_id, "warehouse_id": wh_id, "quantity": 1},
                {"product_id": product_id, "variant_id": medium_id, "warehouse_id": wh_id, "quantity": 2}
            ]),
        )
        .await
        .status,
        200
    );

    let placed = place_draft(&store, &cookie, draft_id, "place-variant-1").await;
    assert_eq!(placed.status, 200);
    let order: Value = serde_json::from_slice(&placed.body).expect("json");
    assert_eq!(
        order["subtotal_minor"],
        1500 + 2 * 1000,
        "variant price when set, product price otherwise"
    );
    let mut prices: Vec<i64> = order["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|l| l["unit_price_minor"].as_i64().expect("price"))
        .collect();
    prices.sort_unstable();
    assert_eq!(prices, vec![1000, 1500]);
}

#[tokio::test]
async fn place_rejects_stored_line_with_foreign_warehouse_and_reserves_nothing() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor_a = create_vendor(&store, &cookie, "Stored A").await;
    let vendor_b = create_vendor(&store, &cookie, "Stored B").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor_a, "SKU-SA-001", 5).await;
    let (_product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor_b, "SKU-SB-001", 5).await;
    let draft = create_draft(&store, &cookie, vendor_a, "draft-stored-1").await;
    let draft_id = draft["id"].as_str().expect("draft id").to_owned();

    // Replace rejects a foreign warehouse, so the line is written straight to storage here.
    let draft_uuid: Uuid = draft_id.parse().expect("uuid");
    let foreign_warehouse: Uuid = warehouse_b.parse().expect("uuid");
    let product_uuid: Uuid = product_a.parse().expect("uuid");
    let mut tx = storage_contract::StoragePort::begin(&store)
        .await
        .expect("begin");
    <storage_postgres::PgTx as storage_contract::OrderOutboxPort>::insert_order_line(
        &mut tx,
        &storage_contract::OrderLineRow {
            id: Uuid::now_v7(),
            order_id: draft_uuid,
            product_id: product_uuid,
            variant_id: None,
            warehouse_id: foreign_warehouse,
            quantity: 1,
            unit_price_minor: 1000,
            line_subtotal_minor: 1000,
            reservation_id: None,
            fulfillment_state: "open".to_owned(),
            fulfillment_ref: None,
            fulfilled_at: None,
            discount_minor: 0,
            tax_minor: 0,
            cgst_minor: 0,
            sgst_minor: 0,
            utgst_minor: 0,
            igst_minor: 0,
            hsn_code: None,
            tax_rate_bps: 0,
            tax_provider: None,
        },
    )
    .await
    .expect("insert foreign line");
    storage_contract::StorageTx::commit(tx)
        .await
        .expect("commit");

    let placed = place_draft(&store, &cookie, &draft_id, "place-stored-1").await;
    assert_eq!(
        placed.status, 422,
        "place rejects a stored line on another vendor's warehouse"
    );
    let (_, reserved, _) = stock_levels(&store, &cookie, &warehouse_a, &product_a).await;
    assert_eq!(
        reserved, 0,
        "no reservation remains after the rejected place"
    );
}

#[tokio::test]
async fn draft_cancel_leaves_stock_unchanged_and_payment_routes_reject_drafts() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Cancel Vendor").await;
    let (product_id, warehouse_id) = seed_catalog(&store, &cookie, vendor, "SKU-DC-001", 4).await;

    let draft = create_draft(&store, &cookie, vendor, "draft-cancel-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");
    assert_eq!(
        put_lines(
            &store,
            &cookie,
            draft_id,
            json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 2}]),
        )
        .await
        .status,
        200
    );
    let cancelled = oneshot(
        &store,
        "POST",
        &format!("/v1/order-drafts/{draft_id}/cancel"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(cancelled.status, 200);
    let cancelled: Value = serde_json::from_slice(&cancelled.body).expect("json");
    assert_eq!(cancelled["state"], "cancelled");
    let (on_hand, reserved, available) =
        stock_levels(&store, &cookie, &warehouse_id, &product_id).await;
    assert_eq!(
        (on_hand, reserved, available),
        (4, 0, 4),
        "draft cancel never touches stock"
    );

    let open = create_draft(&store, &cookie, vendor, "draft-reject-1").await;
    let open_id = open["id"].as_str().expect("draft id");
    assert_eq!(
        put_lines(
            &store,
            &cookie,
            open_id,
            json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 1}]),
        )
        .await
        .status,
        200
    );
    for (path, body) in [
        ("authorize", json!({"payment_ref": "auth-draft"})),
        ("pay", json!({"payment_ref": "pay-draft"})),
        ("fulfill", json!({"fulfillment_ref": "ful-draft"})),
    ] {
        let rejected = oneshot(
            &store,
            "POST",
            &format!("/v1/orders/{open_id}/{path}"),
            Some(&cookie),
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(rejected.status, 409, "{path} must reject a draft");
    }
}

#[tokio::test]
async fn multi_line_pay_commits_and_cancel_releases_every_line_reservation() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Multi Vendor").await;
    let (p1, w1) = seed_catalog(&store, &cookie, vendor, "SKU-ML-001", 10).await;
    let (p2, w2) = seed_catalog(&store, &cookie, vendor, "SKU-ML-002", 10).await;

    let pay_draft = create_draft(&store, &cookie, vendor, "draft-ml-pay").await;
    let pay_id = pay_draft["id"].as_str().expect("id").to_owned();
    put_lines(
        &store,
        &cookie,
        &pay_id,
        json!([
            {"product_id": p1, "warehouse_id": w1, "quantity": 2},
            {"product_id": p2, "warehouse_id": w2, "quantity": 1}
        ]),
    )
    .await;
    assert_eq!(
        place_draft(&store, &cookie, &pay_id, "place-ml-pay")
            .await
            .status,
        200
    );
    assert_eq!(stock_levels(&store, &cookie, &w1, &p1).await, (10, 2, 8));
    assert_eq!(stock_levels(&store, &cookie, &w2, &p2).await, (10, 1, 9));

    let paid = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{pay_id}/pay"),
        Some(&cookie),
        Some(&json!({"payment_ref": "pay-ml-1"}).to_string()),
    )
    .await;
    assert_eq!(paid.status, 200);
    assert_eq!(
        stock_levels(&store, &cookie, &w1, &p1).await,
        (8, 0, 8),
        "pay commits every line"
    );
    assert_eq!(stock_levels(&store, &cookie, &w2, &p2).await, (9, 0, 9));

    let cancel_draft = create_draft(&store, &cookie, vendor, "draft-ml-cancel").await;
    let cancel_id = cancel_draft["id"].as_str().expect("id").to_owned();
    put_lines(
        &store,
        &cookie,
        &cancel_id,
        json!([
            {"product_id": p1, "warehouse_id": w1, "quantity": 3},
            {"product_id": p2, "warehouse_id": w2, "quantity": 2}
        ]),
    )
    .await;
    assert_eq!(
        place_draft(&store, &cookie, &cancel_id, "place-ml-cancel")
            .await
            .status,
        200
    );
    assert_eq!(stock_levels(&store, &cookie, &w1, &p1).await, (8, 3, 5));
    assert_eq!(stock_levels(&store, &cookie, &w2, &p2).await, (9, 2, 7));

    let cancelled = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{cancel_id}/cancel"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(cancelled.status, 200);
    assert_eq!(
        stock_levels(&store, &cookie, &w1, &p1).await,
        (8, 0, 8),
        "cancel releases every line"
    );
    assert_eq!(stock_levels(&store, &cookie, &w2, &p2).await, (9, 0, 9));
}

#[tokio::test]
async fn draft_lines_must_share_one_currency() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Currency Vendor").await;
    let (usd_product, usd_warehouse) =
        seed_catalog(&store, &cookie, vendor, "SKU-CUR-USD", 5).await;
    let inr: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "POST",
            "/v1/products",
            Some(&cookie),
            Some(
                &json!({
                    "vendor_id": vendor,
                    "sku": "SKU-CUR-INR",
                    "title": "Fake rupee product",
                    "currency": "INR",
                    "price_minor": 2000
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let inr_product = inr["id"].as_str().expect("product id").to_owned();
    let draft = create_draft(&store, &cookie, vendor, "draft-currency-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");

    let mixed = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([
            {"product_id": usd_product, "warehouse_id": usd_warehouse, "quantity": 1},
            {"product_id": inr_product, "warehouse_id": usd_warehouse, "quantity": 1}
        ]),
    )
    .await;
    assert_eq!(mixed.status, 422, "lines in two currencies are rejected");
}

#[tokio::test]
async fn place_key_reused_on_another_draft_conflicts_and_reserves_nothing() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Reuse Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-REUSE-001", 10).await;

    let first = create_draft(&store, &cookie, vendor, "draft-reuse-1").await;
    let first_id = first["id"].as_str().expect("draft id");
    let second = create_draft(&store, &cookie, vendor, "draft-reuse-2").await;
    let second_id = second["id"].as_str().expect("draft id");
    for id in [first_id, second_id] {
        assert_eq!(
            put_lines(
                &store,
                &cookie,
                id,
                json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 2}]),
            )
            .await
            .status,
            200
        );
    }

    assert_eq!(
        place_draft(&store, &cookie, first_id, "place-reused-key")
            .await
            .status,
        200
    );
    let reused = place_draft(&store, &cookie, second_id, "place-reused-key").await;
    assert_eq!(
        reused.status, 409,
        "a placement key already used by another order conflicts"
    );

    let (_, reserved, _) = stock_levels(&store, &cookie, &warehouse_id, &product_id).await;
    assert_eq!(reserved, 2, "only the first draft holds stock");
    let fetched: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/order-drafts/{second_id}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    assert_eq!(fetched["state"], "draft", "the second draft stays a draft");
}

#[tokio::test]
async fn draft_rejects_inactive_product_and_inactive_variant_on_replace_and_place() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, DRAFT_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Inactive Vendor").await;
    let (active_product, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-ACT-001", 10).await;
    let warehouse_uuid: Uuid = warehouse_id.parse().expect("uuid");
    let active_product_uuid: Uuid = active_product.parse().expect("uuid");

    let inactive_product_id = Uuid::now_v7();
    let inactive_variant_id = Uuid::now_v7();
    let mut tx = storage_contract::StoragePort::begin(&store)
        .await
        .expect("begin");
    <storage_postgres::PgTx as storage_contract::CatalogInventoryPort>::create_product(
        &mut tx,
        &storage_contract::ProductRow {
            id: inactive_product_id,
            vendor_id: vendor,
            sku: "SKU-INACT-001".to_owned(),
            title: "Inactive Product".to_owned(),
            currency: "USD".to_owned(),
            price_minor: 1000,
            active: false,
            tax_code: None,
        },
    )
    .await
    .expect("create inactive product");
    <storage_postgres::PgTx as storage_contract::CatalogInventoryPort>::create_product_variants(
        &mut tx,
        &[storage_contract::ProductVariantRow {
            id: inactive_variant_id,
            product_id: active_product_uuid,
            sku: "SKU-ACT-001-INACT".to_owned(),
            size: "M".to_owned(),
            color: "Gray".to_owned(),
            price_minor: Some(1200),
            active: false,
        }],
    )
    .await
    .expect("create inactive variant");
    storage_contract::StorageTx::commit(tx)
        .await
        .expect("commit");

    let draft = create_draft(&store, &cookie, vendor, "draft-inactive-1").await;
    let draft_id = draft["id"].as_str().expect("draft id");

    let resp = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([{"product_id": inactive_product_id, "warehouse_id": warehouse_id, "quantity": 1}]),
    )
    .await;
    assert_eq!(resp.status, 422, "inactive product is rejected on replace");

    let resp = put_lines(
        &store,
        &cookie,
        draft_id,
        json!([{"product_id": active_product, "variant_id": inactive_variant_id, "warehouse_id": warehouse_id, "quantity": 1}]),
    )
    .await;
    assert_eq!(resp.status, 422, "inactive variant is rejected on replace");

    // Also verify place rejects a stored line pointing at an inactive product.
    let draft_uuid: Uuid = draft_id.parse().expect("uuid");
    let mut tx = storage_contract::StoragePort::begin(&store)
        .await
        .expect("begin");
    <storage_postgres::PgTx as storage_contract::OrderOutboxPort>::insert_order_line(
        &mut tx,
        &storage_contract::OrderLineRow {
            id: Uuid::now_v7(),
            order_id: draft_uuid,
            product_id: inactive_product_id,
            variant_id: None,
            warehouse_id: warehouse_uuid,
            quantity: 1,
            unit_price_minor: 1000,
            line_subtotal_minor: 1000,
            reservation_id: None,
            fulfillment_state: "open".to_owned(),
            fulfillment_ref: None,
            fulfilled_at: None,
            discount_minor: 0,
            tax_minor: 0,
            cgst_minor: 0,
            sgst_minor: 0,
            utgst_minor: 0,
            igst_minor: 0,
            hsn_code: None,
            tax_rate_bps: 0,
            tax_provider: None,
        },
    )
    .await
    .expect("insert line");
    storage_contract::StorageTx::commit(tx)
        .await
        .expect("commit");

    let placed = place_draft(&store, &cookie, draft_id, "place-inactive-1").await;
    assert_eq!(placed.status, 422, "inactive product is rejected on place");
}

const LINE_FULFILL_PERMISSIONS: &[&str] = &[
    "catalog.read",
    "catalog.write",
    "inventory.manage",
    "order.read",
    "order.write",
    "vendor.create",
    "vendor_employee.create",
    "audit.read",
];

async fn paid_multiline_order(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor: Uuid,
    draft_key: &str,
    place_key: &str,
    lines: Value,
) -> (String, Value) {
    let draft = create_draft(store, cookie, vendor, draft_key).await;
    let order_id = draft["id"].as_str().expect("draft id").to_owned();
    let replaced = put_lines(store, cookie, &order_id, lines).await;
    assert_eq!(replaced.status, 200, "draft lines must be stored");
    assert_eq!(
        place_draft(store, cookie, &order_id, place_key)
            .await
            .status,
        200,
        "draft must place"
    );
    let authorized = oneshot(
        store,
        "POST",
        &format!("/v1/orders/{order_id}/authorize"),
        Some(cookie),
        Some(
            &json!({
                "payment_ref": format!("AUTH-{place_key}"),
                "idempotency_key": format!("auth-{place_key}")
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(authorized.status, 200, "placed order must authorize");
    let paid = oneshot(
        store,
        "POST",
        &format!("/v1/orders/{order_id}/pay"),
        Some(cookie),
        Some(
            &json!({
                "payment_ref": format!("PAY-{place_key}"),
                "idempotency_key": format!("pay-{place_key}")
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(paid.status, 200, "authorized order must pay");
    let body: Value = serde_json::from_slice(
        &oneshot(
            store,
            "GET",
            &format!("/v1/orders/{order_id}"),
            Some(cookie),
            None,
        )
        .await
        .body,
    )
    .expect("paid order json");
    assert_eq!(body["state"], "paid");
    (order_id, body)
}

fn line_by_warehouse<'a>(order: &'a Value, warehouse_id: &str) -> &'a Value {
    order["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .find(|line| line["warehouse_id"] == warehouse_id)
        .unwrap_or_else(|| panic!("missing line for warehouse {warehouse_id}"))
}

fn outbox_topics(body: &Value) -> Vec<String> {
    body["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter_map(|event| event["topic"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn one_named_line_fulfills_while_the_sibling_stays_open_and_the_order_stays_paid() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Line Fulfill Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-LF-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-LF-002", 8).await;

    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-line-ful-1",
        "place-line-ful-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 2}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let stock_a = stock_levels(&store, &cookie, &warehouse_a, &product_a).await;
    let stock_b = stock_levels(&store, &cookie, &warehouse_b, &product_b).await;
    let total_before = paid["total_minor"].clone();
    let discount_before = paid["discount_minor"].clone();
    let shipping_before = paid["shipping_minor"].clone();

    let before_outbox: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/outbox", Some(&cookie), None)
            .await
            .body,
    )
    .expect("outbox json");
    let fulfilled_topics_before = outbox_topics(&before_outbox)
        .into_iter()
        .filter(|topic| topic == "order.fulfilled")
        .count();

    let fulfill = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfillments"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-LINE-001",
                "line_ids": [line_a],
                "idempotency_key": "line-ful-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(fulfill.status, 200, "one named line must fulfill");
    let fulfilled: Value = serde_json::from_slice(&fulfill.body).expect("fulfill json");
    assert_eq!(fulfilled["state"], "paid");
    assert_eq!(fulfilled["total_minor"], total_before);
    assert_eq!(fulfilled["discount_minor"], discount_before);
    assert_eq!(fulfilled["shipping_minor"], shipping_before);
    let named = line_by_warehouse(&fulfilled, &warehouse_a);
    assert_eq!(named["fulfillment_state"], "fulfilled");
    assert_eq!(named["fulfillment_ref"], "MANUAL-LINE-001");
    assert!(
        named["fulfilled_at"].as_str().is_some(),
        "fulfilled line stores fulfilled_at"
    );
    let sibling = line_by_warehouse(&fulfilled, &warehouse_b);
    assert_eq!(sibling["fulfillment_state"], "open");
    assert!(sibling["fulfillment_ref"].is_null());
    assert!(sibling["fulfilled_at"].is_null());

    let fetched: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/orders/{order_id}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("get json");
    assert_eq!(fetched["state"], "paid");
    assert_eq!(
        line_by_warehouse(&fetched, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&fetched, &warehouse_b)["fulfillment_state"],
        "open"
    );
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_a, &product_a).await,
        stock_a
    );
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_b, &product_b).await,
        stock_b
    );

    let after_outbox: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/outbox", Some(&cookie), None)
            .await
            .body,
    )
    .expect("outbox json");
    let fulfilled_topics_after = outbox_topics(&after_outbox)
        .into_iter()
        .filter(|topic| topic == "order.fulfilled")
        .count();
    assert_eq!(
        fulfilled_topics_after, fulfilled_topics_before,
        "partial fulfillment must not append order.fulfilled"
    );

    let audit: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/audit", Some(&cookie), None)
            .await
            .body,
    )
    .expect("audit json");
    let actions: Vec<&str> = audit["events"]
        .as_array()
        .expect("audit array")
        .iter()
        .filter_map(|event| event["action"].as_str())
        .collect();
    assert!(
        actions.contains(&"order.lines_fulfilled"),
        "partial fulfillment writes order.lines_fulfilled"
    );
}

#[tokio::test]
async fn one_fulfillment_request_marks_both_named_lines_and_leaves_the_third_open() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Two Line Fulfill Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-LF-101", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-LF-102", 8).await;
    let (product_c, warehouse_c) = seed_catalog(&store, &cookie, vendor, "SKU-LF-103", 8).await;

    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-line-ful-2",
        "place-line-ful-2",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1},
            {"product_id": product_c, "warehouse_id": warehouse_c, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();

    let fulfill = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfillments"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-LINE-002",
                "line_ids": [line_a, line_b],
                "idempotency_key": "line-ful-2"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(fulfill.status, 200, "both named lines must fulfill");
    let fulfilled: Value = serde_json::from_slice(&fulfill.body).expect("fulfill json");
    assert_eq!(fulfilled["state"], "paid");
    assert_eq!(
        line_by_warehouse(&fulfilled, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&fulfilled, &warehouse_b)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&fulfilled, &warehouse_c)["fulfillment_state"],
        "open"
    );
}

async fn read_order_as_hq(store: &storage_postgres::PgStore, hq: &str, order_id: &str) -> Value {
    let read = oneshot(
        store,
        "GET",
        &format!("/v1/orders/{order_id}"),
        Some(hq),
        None,
    )
    .await;
    assert_eq!(read.status, 200, "headquarters must read the order");
    serde_json::from_slice(&read.body).expect("order json")
}

#[tokio::test]
async fn warehouse_staff_fulfill_only_lines_in_their_warehouse_binding() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Warehouse Scope Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-WS-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-WS-002", 8).await;

    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-wh-scope-1",
        "place-wh-scope-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();

    let staff_a = warehouse_staff_cookie(
        &store,
        &cookie,
        &warehouse_a,
        &["order.write", "order.read"],
    )
    .await;

    let own = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfillments"),
        Some(&staff_a),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-WH-A",
                "line_ids": [line_a],
                "idempotency_key": "wh-scope-own"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        own.status, 200,
        "warehouse staff must fulfill a line in their binding"
    );
    let after_own = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(
        line_by_warehouse(&after_own, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&after_own, &warehouse_b)["fulfillment_state"],
        "open"
    );

    let foreign = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfillments"),
        Some(&staff_a),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-WH-B",
                "line_ids": [line_b],
                "idempotency_key": "wh-scope-foreign"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        foreign.status, 403,
        "warehouse staff must not fulfill another warehouse line"
    );
    let after_foreign = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(
        line_by_warehouse(&after_foreign, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&after_foreign, &warehouse_b)["fulfillment_state"],
        "open"
    );

    let hq_fulfill = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfillments"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-WH-HQ",
                "line_ids": [line_b],
                "idempotency_key": "wh-scope-hq"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        hq_fulfill.status, 200,
        "headquarters must still fulfill either line"
    );
}

#[tokio::test]
async fn vendor_bound_staff_with_order_write_fulfill_a_line_on_that_vendor_order() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Vendor Scope Fulfill").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-VS-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-VS-002", 8).await;

    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-vendor-scope-1",
        "place-vendor-scope-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();

    let vendor_staff =
        vendor_staff_cookie(&store, &cookie, vendor, &["order.write", "order.read"]).await;
    let fulfill = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfillments"),
        Some(&vendor_staff),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-VENDOR-SCOPE",
                "line_ids": [line_a],
                "idempotency_key": "vendor-scope-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        fulfill.status, 200,
        "vendor-bound staff must fulfill a line on that vendor order"
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(
        line_by_warehouse(&after, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&after, &warehouse_b)["fulfillment_state"],
        "open"
    );
}

async fn post_fulfillments(
    store: &storage_postgres::PgStore,
    cookie: &str,
    order_id: &str,
    fulfillment_ref: &str,
    line_ids: Value,
    idempotency_key: &str,
) -> common::Call {
    oneshot(
        store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfillments"),
        Some(cookie),
        Some(
            &json!({
                "fulfillment_ref": fulfillment_ref,
                "line_ids": line_ids,
                "idempotency_key": idempotency_key
            })
            .to_string(),
        ),
    )
    .await
}

#[tokio::test]
async fn fulfillments_reject_empty_unknown_duplicate_and_closed_lines() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Line Reject Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-RJ-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-RJ-002", 8).await;

    let draft = create_draft(&store, &cookie, vendor, "draft-reject-lines").await;
    let draft_id = draft["id"].as_str().expect("draft id").to_owned();
    let draft_reject = post_fulfillments(
        &store,
        &cookie,
        &draft_id,
        "MANUAL-DRAFT",
        json!([Uuid::now_v7()]),
        "reject-draft",
    )
    .await;
    assert_eq!(
        draft_reject.status, 409,
        "draft orders must not fulfill lines"
    );

    let placed = put_lines(
        &store,
        &cookie,
        &draft_id,
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    assert_eq!(placed.status, 200);
    assert_eq!(
        place_draft(&store, &cookie, &draft_id, "place-reject-lines")
            .await
            .status,
        200
    );
    let pending = read_order_as_hq(&store, &cookie, &draft_id).await;
    assert_eq!(pending["state"], "pending");
    let pending_line = pending["lines"][0]["id"].as_str().expect("pending line");
    let pending_reject = post_fulfillments(
        &store,
        &cookie,
        &draft_id,
        "MANUAL-PENDING",
        json!([pending_line]),
        "reject-pending",
    )
    .await;
    assert_eq!(
        pending_reject.status, 409,
        "pending orders must not fulfill lines"
    );

    let authorized = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{draft_id}/authorize"),
        Some(&cookie),
        Some(
            &json!({
                "payment_ref": "AUTH-reject",
                "idempotency_key": "auth-reject"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(authorized.status, 200);
    let authorized_reject = post_fulfillments(
        &store,
        &cookie,
        &draft_id,
        "MANUAL-AUTH",
        json!([pending_line]),
        "reject-authorized",
    )
    .await;
    assert_eq!(
        authorized_reject.status, 409,
        "authorized orders must not fulfill lines"
    );

    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-reject-paid",
        "place-reject-paid",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();

    let empty = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-EMPTY",
        json!([]),
        "reject-empty",
    )
    .await;
    assert_eq!(empty.status, 400, "empty line_ids must be rejected");

    let unknown = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-UNKNOWN",
        json!([Uuid::now_v7()]),
        "reject-unknown",
    )
    .await;
    assert_eq!(unknown.status, 422, "unknown line id must be rejected");

    let duplicate = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-DUP",
        json!([line_a, line_a]),
        "reject-dup",
    )
    .await;
    assert_eq!(duplicate.status, 400, "duplicate line ids must be rejected");

    let first = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-FIRST",
        json!([line_a]),
        "reject-first",
    )
    .await;
    assert_eq!(first.status, 200);
    let again = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-AGAIN",
        json!([line_a]),
        "reject-again",
    )
    .await;
    assert_eq!(
        again.status, 409,
        "a fulfilled line with a new key must conflict"
    );

    storage_postgres::sqlx::query(
        "UPDATE order_lines SET fulfillment_state = 'cancelled' WHERE id = $1",
    )
    .bind(Uuid::parse_str(&line_b).expect("line b uuid"))
    .execute(store.pool())
    .await
    .expect("cancelled line state");
    let cancelled_line = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-CANCELLED-LINE",
        json!([line_b]),
        "reject-cancelled-line",
    )
    .await;
    assert_eq!(cancelled_line.status, 409, "a cancelled line must conflict");

    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(
        line_by_warehouse(&after, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
}

#[tokio::test]
async fn fulfillments_replay_the_same_key_and_reject_a_changed_line_set() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Line Replay Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-RP-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-RP-002", 8).await;

    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-replay-1",
        "place-replay-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();

    let first = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REPLAY",
        json!([line_a]),
        "replay-key",
    )
    .await;
    assert_eq!(first.status, 200);

    let same = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REPLAY",
        json!([line_a]),
        "replay-key",
    )
    .await;
    assert_eq!(
        same.status, 200,
        "same key and same line set must return the current order"
    );
    let replayed: Value = serde_json::from_slice(&same.body).expect("replay json");
    assert_eq!(
        line_by_warehouse(&replayed, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&replayed, &warehouse_b)["fulfillment_state"],
        "open"
    );

    let reversed = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REPLAY",
        json!([line_a]),
        "replay-key",
    )
    .await;
    assert_eq!(reversed.status, 200);

    let changed = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REPLAY",
        json!([line_b]),
        "replay-key",
    )
    .await;
    assert_eq!(
        changed.status, 409,
        "same key and a different line set must conflict"
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(
        line_by_warehouse(&after, &warehouse_b)["fulfillment_state"],
        "open"
    );
}

#[tokio::test]
async fn cancelled_and_fulfilled_orders_reject_line_fulfillment() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Closed Order Vendor").await;
    let (product_id, warehouse_id) = seed_catalog(&store, &cookie, vendor, "SKU-CL-001", 8).await;

    let draft = create_draft(&store, &cookie, vendor, "draft-closed-cancel").await;
    let cancel_id = draft["id"].as_str().expect("draft id").to_owned();
    assert_eq!(
        put_lines(
            &store,
            &cookie,
            &cancel_id,
            json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 1}]),
        )
        .await
        .status,
        200
    );
    assert_eq!(
        place_draft(&store, &cookie, &cancel_id, "place-closed-cancel")
            .await
            .status,
        200
    );
    let pending = read_order_as_hq(&store, &cookie, &cancel_id).await;
    let cancel_line = pending["lines"][0]["id"].as_str().expect("line").to_owned();
    let cancelled = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{cancel_id}/cancel"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(cancelled.status, 200);
    let cancelled_reject = post_fulfillments(
        &store,
        &cookie,
        &cancel_id,
        "MANUAL-CANCELLED",
        json!([cancel_line]),
        "reject-cancelled-order",
    )
    .await;
    assert_eq!(
        cancelled_reject.status, 409,
        "cancelled orders must not fulfill lines"
    );

    let (fulfilled_id, fulfilled_paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-closed-fulfilled",
        "place-closed-fulfilled",
        json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 1}]),
    )
    .await;
    let fulfilled_line = fulfilled_paid["lines"][0]["id"]
        .as_str()
        .expect("fulfilled line")
        .to_owned();
    let whole = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{fulfilled_id}/fulfill"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-WHOLE",
                "idempotency_key": "whole-closed"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(whole.status, 200, "compatibility fulfill must succeed");
    let fulfilled_reject = post_fulfillments(
        &store,
        &cookie,
        &fulfilled_id,
        "MANUAL-AFTER",
        json!([fulfilled_line]),
        "reject-fulfilled-order",
    )
    .await;
    assert_eq!(
        fulfilled_reject.status, 409,
        "fulfilled orders must not fulfill lines"
    );

    let (one_id, one_paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-one-line",
        "place-one-line",
        json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 1}]),
    )
    .await;
    let one_line = one_paid["lines"][0]["id"].as_str().expect("one line");
    let one = post_fulfillments(
        &store,
        &cookie,
        &one_id,
        "MANUAL-ONE",
        json!([one_line]),
        "one-line-name",
    )
    .await;
    assert_eq!(
        one.status, 200,
        "a one-line paid order can name that single line"
    );
}

fn line_ids_in_order(order: &Value) -> Vec<String> {
    order["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|line| line["id"].as_str().expect("line id").to_owned())
        .collect()
}

async fn fulfilled_event_count(store: &storage_postgres::PgStore, cookie: &str) -> usize {
    let outbox: Value = serde_json::from_slice(
        &oneshot(store, "GET", "/v1/outbox", Some(cookie), None)
            .await
            .body,
    )
    .expect("outbox json");
    outbox_topics(&outbox)
        .into_iter()
        .filter(|topic| topic == "order.fulfilled")
        .count()
}

#[tokio::test]
async fn closing_the_last_open_line_fulfills_the_order_once() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Last Line Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-LL-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-LL-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-last-line-1",
        "place-last-line-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let first_ids = line_ids_in_order(&paid);
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();
    let discount = paid["discount_minor"].clone();
    let shipping = paid["shipping_minor"].clone();
    let total = paid["total_minor"].clone();
    let fulfilled_before = fulfilled_event_count(&store, &cookie).await;

    let first = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-FIRST-LINE",
        json!([line_a]),
        "last-line-first",
    )
    .await;
    assert_eq!(first.status, 200, "the first open line must fulfill");
    let partial: Value = serde_json::from_slice(&first.body).expect("partial json");
    assert_eq!(partial["state"], "paid");
    assert_eq!(partial["discount_minor"], discount);
    assert_eq!(partial["shipping_minor"], shipping);
    assert_eq!(partial["total_minor"], total);
    assert_eq!(
        fulfilled_event_count(&store, &cookie).await,
        fulfilled_before,
        "a partial fulfillment must not append order.fulfilled"
    );
    let after_partial = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(line_ids_in_order(&after_partial), first_ids);

    let second = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-LAST-LINE",
        json!([line_b]),
        "last-line-second",
    )
    .await;
    assert_eq!(second.status, 200, "the last open line must fulfill");
    let completed: Value = serde_json::from_slice(&second.body).expect("completed json");
    assert_eq!(completed["state"], "fulfilled");
    assert_eq!(completed["fulfillment_ref"], "MANUAL-LAST-LINE");
    assert_eq!(completed["discount_minor"], discount);
    assert_eq!(completed["shipping_minor"], shipping);
    assert_eq!(completed["total_minor"], total);
    assert_eq!(
        line_by_warehouse(&completed, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&completed, &warehouse_b)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        fulfilled_event_count(&store, &cookie).await,
        fulfilled_before + 1,
        "closing the last open line appends order.fulfilled once"
    );
    let fetched = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(fetched["state"], "fulfilled");
    assert_eq!(fetched["fulfillment_ref"], "MANUAL-LAST-LINE");
    assert_eq!(line_ids_in_order(&fetched), first_ids);
}

#[tokio::test]
async fn cancelled_line_counts_as_closed_when_the_remaining_line_fulfills() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Cancelled Closed Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-CC-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-CC-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-cancelled-closed-1",
        "place-cancelled-closed-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();

    storage_postgres::sqlx::query(
        "UPDATE order_lines SET fulfillment_state = 'cancelled' WHERE id = $1",
    )
    .bind(Uuid::parse_str(&line_b).expect("line b uuid"))
    .execute(store.pool())
    .await
    .expect("cancelled line state");

    let closed = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REMAINING",
        json!([line_a]),
        "cancelled-closed-1",
    )
    .await;
    assert_eq!(
        closed.status, 200,
        "the remaining open line must fulfill beside a cancelled line"
    );
    let completed: Value = serde_json::from_slice(&closed.body).expect("completed json");
    assert_eq!(completed["state"], "fulfilled");
    assert_eq!(completed["fulfillment_ref"], "MANUAL-REMAINING");
    assert_eq!(
        line_by_warehouse(&completed, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&completed, &warehouse_b)["fulfillment_state"],
        "cancelled"
    );
}

#[tokio::test]
async fn one_line_order_fulfills_and_replay_does_not_emit_again() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "One Line Complete Vendor").await;
    let (product_id, warehouse_id) = seed_catalog(&store, &cookie, vendor, "SKU-OL-001", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-one-complete-1",
        "place-one-complete-1",
        json!([{"product_id": product_id, "warehouse_id": warehouse_id, "quantity": 1}]),
    )
    .await;
    let line_id = paid["lines"][0]["id"]
        .as_str()
        .expect("one line")
        .to_owned();
    let fulfilled_before = fulfilled_event_count(&store, &cookie).await;

    let first = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-ONE-LINE",
        json!([line_id]),
        "one-line-complete",
    )
    .await;
    assert_eq!(first.status, 200, "the single line must fulfill");
    let completed: Value = serde_json::from_slice(&first.body).expect("completed json");
    assert_eq!(completed["state"], "fulfilled");
    assert_eq!(completed["fulfillment_ref"], "MANUAL-ONE-LINE");
    assert_eq!(
        completed["lines"][0]["fulfillment_state"], "fulfilled",
        "the single line is closed"
    );
    assert_eq!(
        fulfilled_event_count(&store, &cookie).await,
        fulfilled_before + 1
    );

    let replay = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-ONE-LINE",
        json!([line_id]),
        "one-line-complete",
    )
    .await;
    assert_eq!(replay.status, 200, "the same key must replay");
    assert_eq!(
        fulfilled_event_count(&store, &cookie).await,
        fulfilled_before + 1,
        "replaying the closing key must not append a second order.fulfilled"
    );
}

#[tokio::test]
async fn compatibility_fulfill_closes_remaining_open_lines_and_leaves_stock() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Compat Close Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-CF-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-CF-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-compat-close-1",
        "place-compat-close-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let stock_a = stock_levels(&store, &cookie, &warehouse_a, &product_a).await;
    let stock_b = stock_levels(&store, &cookie, &warehouse_b, &product_b).await;
    let discount = paid["discount_minor"].clone();
    let shipping = paid["shipping_minor"].clone();
    let total = paid["total_minor"].clone();

    let partial = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-PARTIAL",
        json!([line_a]),
        "compat-partial",
    )
    .await;
    assert_eq!(partial.status, 200);

    let closed = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-COMPAT",
                "idempotency_key": "compat-close-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        closed.status, 200,
        "compatibility fulfill closes remaining open lines"
    );
    let completed: Value = serde_json::from_slice(&closed.body).expect("compat json");
    assert_eq!(completed["state"], "fulfilled");
    assert_eq!(completed["fulfillment_ref"], "MANUAL-COMPAT");
    assert_eq!(completed["discount_minor"], discount);
    assert_eq!(completed["shipping_minor"], shipping);
    assert_eq!(completed["total_minor"], total);

    let fetched = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(fetched["state"], "fulfilled");
    assert_eq!(
        line_by_warehouse(&fetched, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&fetched, &warehouse_b)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&fetched, &warehouse_b)["fulfillment_ref"],
        "MANUAL-COMPAT"
    );
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_a, &product_a).await,
        stock_a
    );
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_b, &product_b).await,
        stock_b
    );

    let retry = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-COMPAT",
                "idempotency_key": "compat-close-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(retry.status, 200, "the stored fulfill key must replay");
}

#[tokio::test]
async fn warehouse_staff_compatibility_fulfill_only_when_every_open_line_is_bound() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Compat Warehouse Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-CW-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-CW-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-compat-wh-1",
        "place-compat-wh-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();
    let staff_a = warehouse_staff_cookie(
        &store,
        &cookie,
        &warehouse_a,
        &["order.write", "order.read"],
    )
    .await;

    let blocked = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&staff_a),
        Some(&json!({ "fulfillment_ref": "MANUAL-WH-BLOCK" }).to_string()),
    )
    .await;
    assert_eq!(
        blocked.status, 403,
        "warehouse staff cannot close a line outside their binding"
    );
    let after_block = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(after_block["state"], "paid");
    assert_eq!(
        line_by_warehouse(&after_block, &warehouse_a)["fulfillment_state"],
        "open"
    );
    assert_eq!(
        line_by_warehouse(&after_block, &warehouse_b)["fulfillment_state"],
        "open"
    );

    let other = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-WH-B",
        json!([line_b]),
        "compat-wh-other",
    )
    .await;
    assert_eq!(other.status, 200);

    let allowed = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&staff_a),
        Some(&json!({ "fulfillment_ref": "MANUAL-WH-A" }).to_string()),
    )
    .await;
    assert_eq!(
        allowed.status, 200,
        "warehouse staff may close the remaining bound line"
    );
    let fetched = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(fetched["state"], "fulfilled");
    assert_eq!(fetched["fulfillment_ref"], "MANUAL-WH-A");
    assert_eq!(
        line_by_warehouse(&fetched, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&fetched, &warehouse_b)["fulfillment_state"],
        "fulfilled"
    );
}

#[tokio::test]
async fn order_read_returns_line_fulfillment_ref_and_fulfilled_at() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Read Fields Vendor").await;
    let other_vendor = create_vendor(&store, &cookie, "Read Fields Other Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-RF-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-RF-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-read-fields-1",
        "place-read-fields-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();

    let fulfill = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-READ-FIELDS",
        json!([line_a]),
        "read-fields-1",
    )
    .await;
    assert_eq!(
        fulfill.status, 200,
        "named line must fulfill before the read"
    );

    let fetched = read_order_as_hq(&store, &cookie, &order_id).await;
    let named = line_by_warehouse(&fetched, &warehouse_a);
    assert_eq!(named["fulfillment_state"], "fulfilled");
    assert_eq!(named["fulfillment_ref"], "MANUAL-READ-FIELDS");
    assert!(
        named["fulfilled_at"].as_str().is_some(),
        "order read returns fulfilled_at on the closed line"
    );
    let sibling = line_by_warehouse(&fetched, &warehouse_b);
    assert_eq!(sibling["fulfillment_state"], "open");
    assert!(sibling["fulfillment_ref"].is_null());
    assert!(sibling["fulfilled_at"].is_null());

    let reader = vendor_staff_cookie(&store, &cookie, vendor, &["order.read"]).await;
    let own_read = oneshot(
        &store,
        "GET",
        &format!("/v1/orders/{order_id}"),
        Some(&reader),
        None,
    )
    .await;
    assert_eq!(
        own_read.status, 200,
        "vendor staff with order.read can read the order"
    );
    let own: Value = serde_json::from_slice(&own_read.body).expect("vendor read json");
    assert_eq!(
        line_by_warehouse(&own, &warehouse_a)["fulfillment_ref"],
        "MANUAL-READ-FIELDS"
    );

    let outsider = vendor_staff_cookie(&store, &cookie, other_vendor, &["order.read"]).await;
    let denied = oneshot(
        &store,
        "GET",
        &format!("/v1/orders/{order_id}"),
        Some(&outsider),
        None,
    )
    .await;
    assert_eq!(
        denied.status, 403,
        "order read stays scoped to the stored vendor"
    );
}

#[tokio::test]
async fn line_from_another_order_returns_422_and_changes_neither_order() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Foreign Line Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-FO-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-FO-002", 8).await;

    let (order_a, paid_a) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-foreign-a",
        "place-foreign-a",
        json!([{"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1}]),
    )
    .await;
    let (order_b, paid_b) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-foreign-b",
        "place-foreign-b",
        json!([{"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}]),
    )
    .await;
    let line_b = paid_b["lines"][0]["id"]
        .as_str()
        .expect("order b line")
        .to_owned();

    let rejected = post_fulfillments(
        &store,
        &cookie,
        &order_a,
        "MANUAL-FOREIGN",
        json!([line_b]),
        "foreign-line-1",
    )
    .await;
    assert_eq!(
        rejected.status, 422,
        "a line that belongs to another order must be rejected"
    );

    let after_a = read_order_as_hq(&store, &cookie, &order_a).await;
    let after_b = read_order_as_hq(&store, &cookie, &order_b).await;
    assert_eq!(after_a["state"], "paid");
    assert_eq!(after_b["state"], "paid");
    assert_eq!(after_a["lines"][0]["fulfillment_state"], "open");
    assert_eq!(after_b["lines"][0]["fulfillment_state"], "open");
    assert_eq!(after_a["lines"][0]["id"], paid_a["lines"][0]["id"]);
}

#[tokio::test]
async fn replay_accepts_the_same_two_line_set_in_reverse_order() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Reverse Replay Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-RR-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-RR-002", 8).await;
    let (product_c, warehouse_c) = seed_catalog(&store, &cookie, vendor, "SKU-RR-003", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-reverse-replay-1",
        "place-reverse-replay-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1},
            {"product_id": product_c, "warehouse_id": warehouse_c, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();
    let line_c = line_by_warehouse(&paid, &warehouse_c)["id"]
        .as_str()
        .expect("line c")
        .to_owned();

    let first = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REVERSE",
        json!([line_a, line_b]),
        "reverse-replay-1",
    )
    .await;
    assert_eq!(first.status, 200, "the first two-line fulfill must succeed");

    let reversed = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REVERSE",
        json!([line_b, line_a]),
        "reverse-replay-1",
    )
    .await;
    assert_eq!(
        reversed.status, 200,
        "the same line set in reverse order must replay"
    );
    let replayed: Value = serde_json::from_slice(&reversed.body).expect("replay json");
    assert_eq!(replayed["state"], "paid");
    assert_eq!(
        line_by_warehouse(&replayed, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&replayed, &warehouse_b)["fulfillment_state"],
        "fulfilled"
    );
    assert_eq!(
        line_by_warehouse(&replayed, &warehouse_c)["fulfillment_state"],
        "open"
    );

    let changed = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REVERSE",
        json!([line_a, line_c]),
        "reverse-replay-1",
    )
    .await;
    assert_eq!(
        changed.status, 409,
        "the same key with a different line set must conflict"
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(
        line_by_warehouse(&after, &warehouse_c)["fulfillment_state"],
        "open"
    );
}

#[tokio::test]
async fn warehouse_staff_mixed_lines_return_403_and_change_no_line() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Mixed Warehouse Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-MX-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-MX-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-mixed-wh-1",
        "place-mixed-wh-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();
    let staff_a = warehouse_staff_cookie(
        &store,
        &cookie,
        &warehouse_a,
        &["order.write", "order.read"],
    )
    .await;

    let mixed = post_fulfillments(
        &store,
        &staff_a,
        &order_id,
        "MANUAL-MIXED",
        json!([line_a, line_b]),
        "mixed-wh-1",
    )
    .await;
    assert_eq!(
        mixed.status, 403,
        "a request that names a line outside the warehouse binding must be forbidden"
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(after["state"], "paid");
    assert_eq!(
        line_by_warehouse(&after, &warehouse_a)["fulfillment_state"],
        "open"
    );
    assert_eq!(
        line_by_warehouse(&after, &warehouse_b)["fulfillment_state"],
        "open"
    );
}

#[tokio::test]
async fn staff_without_order_write_cannot_fulfill_a_named_line() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "No Write Fulfill Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-NW-001", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-no-write-1",
        "place-no-write-1",
        json!([{"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1}]),
    )
    .await;
    let line_a = paid["lines"][0]["id"].as_str().expect("line").to_owned();
    let reader = vendor_staff_cookie(&store, &cookie, vendor, &["order.read"]).await;

    let denied = post_fulfillments(
        &store,
        &reader,
        &order_id,
        "MANUAL-NO-WRITE",
        json!([line_a]),
        "no-write-1",
    )
    .await;
    assert_eq!(
        denied.status, 403,
        "fulfillment requires the order.write grant"
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(after["state"], "paid");
    assert_eq!(after["lines"][0]["fulfillment_state"], "open");
}

#[tokio::test]
async fn empty_required_fulfillment_fields_return_400_and_leave_lines_open() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Empty Field Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-EF-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-EF-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-empty-fields-1",
        "place-empty-fields-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();

    let empty_lines = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-EMPTY-LINES",
        json!([]),
        "empty-fields-lines",
    )
    .await;
    assert_eq!(empty_lines.status, 400, "empty line_ids must return 400");

    let empty_ref = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "",
        json!([line_a]),
        "empty-fields-ref",
    )
    .await;
    assert_eq!(
        empty_ref.status, 400,
        "empty fulfillment_ref must return 400"
    );

    let empty_key = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-EMPTY-KEY",
        json!([line_a]),
        "",
    )
    .await;
    assert_eq!(
        empty_key.status, 400,
        "empty idempotency_key must return 400"
    );

    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(after["state"], "paid");
    assert_eq!(
        line_by_warehouse(&after, &warehouse_a)["fulfillment_state"],
        "open"
    );
    assert_eq!(
        line_by_warehouse(&after, &warehouse_b)["fulfillment_state"],
        "open"
    );
}

#[tokio::test]
async fn replay_rejects_staff_outside_the_stored_vendor_and_warehouse() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Replay Scope Vendor").await;
    let other_vendor = create_vendor(&store, &cookie, "Replay Scope Other Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-RS-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-RS-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-replay-scope-1",
        "place-replay-scope-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();

    let first = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REPLAY-SCOPE",
        json!([line_a.clone()]),
        "replay-scope-1",
    )
    .await;
    assert_eq!(first.status, 200, "headquarters fulfill must succeed first");

    let outsider = vendor_staff_cookie(
        &store,
        &cookie,
        other_vendor,
        &["order.write", "order.read"],
    )
    .await;
    let outsider_replay = post_fulfillments(
        &store,
        &outsider,
        &order_id,
        "MANUAL-REPLAY-SCOPE",
        json!([line_a.clone()]),
        "replay-scope-1",
    )
    .await;
    assert_eq!(
        outsider_replay.status, 403,
        "another vendor's staff must not replay a fulfillment key"
    );

    let staff_b = warehouse_staff_cookie(
        &store,
        &cookie,
        &warehouse_b,
        &["order.write", "order.read"],
    )
    .await;
    let foreign_replay = post_fulfillments(
        &store,
        &staff_b,
        &order_id,
        "MANUAL-REPLAY-SCOPE",
        json!([line_a]),
        "replay-scope-1",
    )
    .await;
    assert_eq!(
        foreign_replay.status, 403,
        "warehouse staff must not replay a key for another warehouse line"
    );

    let own_replay = post_fulfillments(
        &store,
        &cookie,
        &order_id,
        "MANUAL-REPLAY-SCOPE",
        json!([line_by_warehouse(&paid, &warehouse_a)["id"]
            .as_str()
            .expect("line a")]),
        "replay-scope-1",
    )
    .await;
    assert_eq!(
        own_replay.status, 200,
        "headquarters must still replay the matching key"
    );

    let closed = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-REPLAY-COMPAT",
                "idempotency_key": "replay-scope-compat"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        closed.status, 200,
        "compatibility fulfill must close the order"
    );

    let outsider_compat = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&outsider),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-REPLAY-COMPAT",
                "idempotency_key": "replay-scope-compat"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        outsider_compat.status, 403,
        "another vendor's staff must not replay compatibility fulfill"
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(after["state"], "fulfilled");
    assert_eq!(
        line_by_warehouse(&after, &warehouse_a)["fulfillment_state"],
        "fulfilled"
    );
}

#[tokio::test]
async fn warehouse_fulfillment_response_omits_lines_outside_the_binding() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Warehouse Response Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-WR-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-WR-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-wh-response-1",
        "place-wh-response-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let staff_a = warehouse_staff_cookie(
        &store,
        &cookie,
        &warehouse_a,
        &["order.write", "order.read"],
    )
    .await;

    let denied_read = oneshot(
        &store,
        "GET",
        &format!("/v1/orders/{order_id}"),
        Some(&staff_a),
        None,
    )
    .await;
    assert_eq!(
        denied_read.status, 403,
        "warehouse staff stay unable to read the vendor order"
    );

    let fulfill = post_fulfillments(
        &store,
        &staff_a,
        &order_id,
        "MANUAL-WH-RESPONSE",
        json!([line_a]),
        "wh-response-1",
    )
    .await;
    assert_eq!(
        fulfill.status, 200,
        "warehouse staff fulfill their own line"
    );
    let body: Value = serde_json::from_slice(&fulfill.body).expect("warehouse fulfill json");
    let lines = body["lines"].as_array().expect("fulfillment lines");
    assert_eq!(
        lines.len(),
        1,
        "warehouse fulfillment response must omit lines outside the binding"
    );
    assert_eq!(lines[0]["warehouse_id"], warehouse_a);
    assert!(
        lines.iter().all(|line| line["product_id"] != product_b),
        "the other warehouse product must stay out of the fulfillment response"
    );

    let replay = post_fulfillments(
        &store,
        &staff_a,
        &order_id,
        "MANUAL-WH-RESPONSE",
        json!([line_by_warehouse(&paid, &warehouse_a)["id"]
            .as_str()
            .expect("line a")]),
        "wh-response-1",
    )
    .await;
    assert_eq!(
        replay.status, 200,
        "warehouse staff must replay their own key"
    );
    let replayed: Value = serde_json::from_slice(&replay.body).expect("warehouse replay json");
    assert_eq!(
        replayed["lines"].as_array().expect("replay lines").len(),
        1,
        "warehouse replay must omit lines outside the binding"
    );

    let hq = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(hq["lines"].as_array().expect("hq lines").len(), 2);
    assert_eq!(
        line_by_warehouse(&hq, &warehouse_b)["fulfillment_state"],
        "open"
    );
}

#[tokio::test]
async fn compatibility_fulfill_replay_returns_the_closed_lines() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Compat Replay Lines Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-CR-001", 8).await;
    let (order_id, _paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-compat-replay-1",
        "place-compat-replay-1",
        json!([{"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1}]),
    )
    .await;

    let body = json!({
        "fulfillment_ref": "MANUAL-COMPAT-REPLAY",
        "idempotency_key": "compat-replay-lines"
    })
    .to_string();
    let first = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(&body),
    )
    .await;
    assert_eq!(first.status, 200, "compatibility fulfill must succeed");
    let fulfilled: Value = serde_json::from_slice(&first.body).expect("compat json");
    assert_eq!(
        fulfilled["lines"][0]["fulfillment_state"], "fulfilled",
        "first compatibility response includes the closed line"
    );

    let replay = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(&body),
    )
    .await;
    assert_eq!(replay.status, 200, "compatibility replay must succeed");
    let replayed: Value = serde_json::from_slice(&replay.body).expect("compat replay json");
    assert_eq!(replayed["state"], "fulfilled");
    assert_eq!(
        replayed["lines"][0]["fulfillment_state"], "fulfilled",
        "compatibility replay must return the same line state as the first success"
    );
    assert_eq!(
        replayed["lines"][0]["fulfillment_ref"],
        "MANUAL-COMPAT-REPLAY"
    );
}

#[tokio::test]
async fn headquarters_return_of_one_paid_line_restocks_and_leaves_sale_totals() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Return Tracer Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-RT-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-RT-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-return-tracer-1",
        "place-return-tracer-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 2},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let stock_a = stock_levels(&store, &cookie, &warehouse_a, &product_a).await;
    let stock_b = stock_levels(&store, &cookie, &warehouse_b, &product_b).await;
    let total = paid["total_minor"].clone();
    let discount = paid["discount_minor"].clone();
    let shipping = paid["shipping_minor"].clone();

    let returned = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/returns"),
        Some(&cookie),
        Some(
            &json!({
                "line_id": line_a,
                "idempotency_key": "return-tracer-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(returned.status, 200, "one paid line must return");
    let body: Value = serde_json::from_slice(&returned.body).expect("return json");
    assert_eq!(body["state"], "paid");
    assert_eq!(body["total_minor"], total);
    assert_eq!(body["discount_minor"], discount);
    assert_eq!(body["shipping_minor"], shipping);
    assert_eq!(body["refunded_minor"], 0);
    let returns = body["returns"].as_array().expect("returns");
    assert_eq!(returns.len(), 1);
    assert_eq!(returns[0]["line_id"], line_a);
    assert_eq!(returns[0]["refund_minor"], 0);

    let after_a = stock_levels(&store, &cookie, &warehouse_a, &product_a).await;
    assert_eq!(
        after_a.0,
        stock_a.0 + 2,
        "return restocks the line quantity"
    );
    assert_eq!(after_a.1, stock_a.1, "restock leaves reserved unchanged");
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_b, &product_b).await,
        stock_b
    );

    let fetched = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(fetched["returns"].as_array().expect("returns").len(), 1);
    assert_eq!(fetched["refunded_minor"], 0);

    let outbox: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/outbox", Some(&cookie), None)
            .await
            .body,
    )
    .expect("outbox json");
    assert!(
        outbox_topics(&outbox)
            .iter()
            .any(|topic| topic == "order.returned"),
        "a return appends order.returned"
    );
}

async fn post_return(
    store: &storage_postgres::PgStore,
    cookie: &str,
    order_id: &str,
    line_id: &str,
    key: &str,
    refund_minor: Option<i64>,
) -> common::Call {
    let mut body = json!({
        "line_id": line_id,
        "idempotency_key": key
    });
    if let Some(amount) = refund_minor {
        body["refund_minor"] = json!(amount);
    }
    oneshot(
        store,
        "POST",
        &format!("/v1/orders/{order_id}/returns"),
        Some(cookie),
        Some(&body.to_string()),
    )
    .await
}

#[tokio::test]
async fn refund_within_captured_amount_is_recorded_and_over_capture_changes_nothing() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Refund Cap Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-RF-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-RF-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-refund-cap-1",
        "place-refund-cap-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();
    let total = paid["total_minor"].as_i64().expect("total");
    let partial = total - 1;
    let stock_b = stock_levels(&store, &cookie, &warehouse_b, &product_b).await;

    let first = post_return(
        &store,
        &cookie,
        &order_id,
        &line_a,
        "refund-cap-1",
        Some(partial),
    )
    .await;
    assert_eq!(
        first.status, 200,
        "a refund within the captured amount must record"
    );
    let recorded: Value = serde_json::from_slice(&first.body).expect("refund json");
    assert_eq!(recorded["refunded_minor"], partial);
    assert_eq!(recorded["total_minor"], total);

    let replay = post_return(
        &store,
        &cookie,
        &order_id,
        &line_a,
        "refund-cap-1",
        Some(partial),
    )
    .await;
    assert_eq!(replay.status, 200, "the same return key must replay");
    let replayed: Value = serde_json::from_slice(&replay.body).expect("replay json");
    assert_eq!(replayed["refunded_minor"], partial);

    let changed = post_return(&store, &cookie, &order_id, &line_a, "refund-cap-1", Some(1)).await;
    assert_eq!(
        changed.status, 409,
        "the same key with a different refund must conflict"
    );

    let over = post_return(&store, &cookie, &order_id, &line_b, "refund-cap-2", Some(2)).await;
    assert_eq!(
        over.status, 422,
        "a refund above the remaining captured amount must be rejected"
    );
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_b, &product_b).await,
        stock_b
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(after["refunded_minor"], partial);
    assert_eq!(after["returns"].as_array().expect("returns").len(), 1);

    let zero = post_return(&store, &cookie, &order_id, &line_b, "refund-cap-0", Some(0)).await;
    assert_eq!(zero.status, 400, "a present refund of 0 must be rejected");

    let outbox: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/outbox", Some(&cookie), None)
            .await
            .body,
    )
    .expect("outbox json");
    assert!(
        outbox_topics(&outbox)
            .iter()
            .any(|topic| topic == "order.refunded"),
        "a recorded refund appends order.refunded"
    );
}

#[tokio::test]
async fn fulfilled_line_returns_once_and_pending_order_rejects_return() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Fulfilled Return Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-FR-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-FR-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-fulfilled-return-1",
        "place-fulfilled-return-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();
    let fulfill = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/fulfill"),
        Some(&cookie),
        Some(
            &json!({
                "fulfillment_ref": "MANUAL-RETURN",
                "idempotency_key": "fulfill-before-return"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(fulfill.status, 200);
    let stock_a = stock_levels(&store, &cookie, &warehouse_a, &product_a).await;

    let returned = post_return(
        &store,
        &cookie,
        &order_id,
        &line_a,
        "fulfilled-return-1",
        None,
    )
    .await;
    assert_eq!(returned.status, 200, "a fulfilled line must return");
    let body: Value = serde_json::from_slice(&returned.body).expect("return json");
    assert_eq!(body["state"], "fulfilled");
    let after = stock_levels(&store, &cookie, &warehouse_a, &product_a).await;
    assert_eq!(after.0, stock_a.0 + 1);

    let again = post_return(
        &store,
        &cookie,
        &order_id,
        &line_a,
        "fulfilled-return-2",
        None,
    )
    .await;
    assert_eq!(again.status, 409, "a line may be returned once");
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_a, &product_a).await,
        after
    );

    let draft = create_draft(&store, &cookie, vendor, "draft-return-pending-1").await;
    let pending_id = draft["id"].as_str().expect("draft id").to_owned();
    let replaced = put_lines(
        &store,
        &cookie,
        &pending_id,
        json!([{"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}]),
    )
    .await;
    assert_eq!(replaced.status, 200);
    let placed = place_draft(&store, &cookie, &pending_id, "place-return-pending-1").await;
    assert_eq!(placed.status, 200);
    let pending: Value = serde_json::from_slice(&placed.body).expect("placed json");
    let pending_line = pending["lines"][0]["id"].as_str().expect("pending line");
    let stock_b = stock_levels(&store, &cookie, &warehouse_b, &product_b).await;
    let rejected = post_return(
        &store,
        &cookie,
        &pending_id,
        pending_line,
        "pending-return-1",
        None,
    )
    .await;
    assert_eq!(rejected.status, 409, "a pending order cannot be returned");
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_b, &product_b).await,
        stock_b
    );
    let _ = line_b;
}

#[tokio::test]
async fn warehouse_staff_return_only_lines_in_their_binding() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, LINE_FULFILL_PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Warehouse Return Vendor").await;
    let (product_a, warehouse_a) = seed_catalog(&store, &cookie, vendor, "SKU-WR-001", 8).await;
    let (product_b, warehouse_b) = seed_catalog(&store, &cookie, vendor, "SKU-WR-002", 8).await;
    let (order_id, paid) = paid_multiline_order(
        &store,
        &cookie,
        vendor,
        "draft-warehouse-return-1",
        "place-warehouse-return-1",
        json!([
            {"product_id": product_a, "warehouse_id": warehouse_a, "quantity": 1},
            {"product_id": product_b, "warehouse_id": warehouse_b, "quantity": 1}
        ]),
    )
    .await;
    let line_a = line_by_warehouse(&paid, &warehouse_a)["id"]
        .as_str()
        .expect("line a")
        .to_owned();
    let line_b = line_by_warehouse(&paid, &warehouse_b)["id"]
        .as_str()
        .expect("line b")
        .to_owned();
    let staff_a = warehouse_staff_cookie(
        &store,
        &cookie,
        &warehouse_a,
        &["order.write", "order.read"],
    )
    .await;
    let stock_b = stock_levels(&store, &cookie, &warehouse_b, &product_b).await;

    let own = post_return(
        &store,
        &staff_a,
        &order_id,
        &line_a,
        "warehouse-return-1",
        None,
    )
    .await;
    assert_eq!(own.status, 200, "warehouse staff may return their own line");
    let own_body: Value = serde_json::from_slice(&own.body).expect("warehouse return json");
    let visible = own_body["returns"].as_array().expect("returns");
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["line_id"], line_a);

    let other = post_return(
        &store,
        &staff_a,
        &order_id,
        &line_b,
        "warehouse-return-2",
        None,
    )
    .await;
    assert_eq!(
        other.status, 403,
        "a line outside the warehouse binding is forbidden"
    );
    assert_eq!(
        stock_levels(&store, &cookie, &warehouse_b, &product_b).await,
        stock_b
    );
    let after = read_order_as_hq(&store, &cookie, &order_id).await;
    assert_eq!(after["returns"].as_array().expect("returns").len(), 1);
}
