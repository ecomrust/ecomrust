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
