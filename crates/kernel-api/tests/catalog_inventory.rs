//! Integration tests for catalog products, warehouses, and atomic durable stock reservations.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = format!("hq-cat-{}@example.test", Uuid::now_v7().simple());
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
async fn catalog_and_atomic_reservations_prevent_oversell_and_support_release_and_commit() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write", "inventory.manage"]).await;
    let vendor_id = Uuid::now_v7();

    // 1. Create product
    let prod_resp = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": "SKU-WIDGET-001",
                "title": "Widget",
                "currency": "USD",
                "price_minor": 2500
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(prod_resp.status, 201);
    let prod: Value = serde_json::from_slice(&prod_resp.body).expect("json");
    let product_id = prod["id"].as_str().expect("product id");

    // 2. Create warehouse
    let wh_resp = oneshot(
        &store,
        "POST",
        "/v1/catalog/warehouses",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "code": "WH-EAST-1",
                "name": "East Fulfillment"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(wh_resp.status, 201);
    let wh: Value = serde_json::from_slice(&wh_resp.body).expect("json");
    let warehouse_id = wh["id"].as_str().expect("warehouse id");

    // 3. Set on_hand = 5
    let inv_uri = format!("/v1/inventory/{warehouse_id}/{product_id}");
    let inv_resp = oneshot(
        &store,
        "PUT",
        &inv_uri,
        Some(&cookie),
        Some(&json!({ "on_hand": 5 }).to_string()),
    )
    .await;
    assert_eq!(inv_resp.status, 200);
    let inv: Value = serde_json::from_slice(&inv_resp.body).expect("json");
    assert_eq!(inv["available"], 5);

    // 4. Reserve 3 (succeeds)
    let res1 = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 3,
                "idempotency_key": "idem-res-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res1.status, 201);
    let res1_body: Value = serde_json::from_slice(&res1.body).expect("json");
    let res1_id = res1_body["id"].as_str().expect("res1 id");

    // 5. Idempotent replay returns same reservation id without double-reserving
    let res1_replay = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 3,
                "idempotency_key": "idem-res-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res1_replay.status, 201);
    let replay_body: Value = serde_json::from_slice(&res1_replay.body).expect("json");
    assert_eq!(replay_body["id"], res1_id);

    // 6. Attempt to reserve 3 more fails with 409 Conflict (only 2 available)
    let oversell = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 3,
                "idempotency_key": "idem-res-oversell"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(oversell.status, 409);

    // 7. Release res1 -> available returns to 5
    let rel = oneshot(
        &store,
        "POST",
        &format!("/v1/reservations/{res1_id}/release"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(rel.status, 200);

    // 8. Reserve 4 and commit -> on_hand = 1, reserved = 0, available = 1
    let res2 = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 4,
                "idempotency_key": "idem-res-2"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res2.status, 201);
    let res2_body: Value = serde_json::from_slice(&res2.body).expect("json");
    let res2_id = res2_body["id"].as_str().expect("res2 id");

    let commit = oneshot(
        &store,
        "POST",
        &format!("/v1/reservations/{res2_id}/commit"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(commit.status, 200);

    let final_inv = oneshot(&store, "GET", &inv_uri, Some(&cookie), None).await;
    assert_eq!(final_inv.status, 200);
    let final_body: Value = serde_json::from_slice(&final_inv.body).expect("json");
    assert_eq!(final_body["on_hand"], 1);
    assert_eq!(final_body["reserved"], 0);
    assert_eq!(final_body["available"], 1);
}
