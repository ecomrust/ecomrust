//! Promotion apply and shipping quote routes against real Postgres.
//!
//! Catalog rows use obviously fake vendors, SKUs, and warehouses.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

const PERMISSIONS: &[&str] = &[
    "catalog.read",
    "catalog.write",
    "inventory.manage",
    "order.read",
    "order.write",
    "audit.read",
    "vendor.create",
];

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = format!("hq-promo-{}@example.test", Uuid::now_v7().simple());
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

async fn seed_catalog(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    sku: &str,
    price_minor: i64,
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
                    "title": "Fake promotion product",
                    "currency": "USD",
                    "price_minor": price_minor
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
                    "code": format!("WH-{}", Uuid::now_v7().simple()),
                    "name": "Fake warehouse"
                })
                .to_string(),
            ),
        )
        .await
        .body,
    )
    .expect("json");
    let warehouse_id = wh["id"].as_str().expect("warehouse_id").to_owned();

    let inv = oneshot(
        store,
        "PUT",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(cookie),
        Some(&json!({ "on_hand": 10 }).to_string()),
    )
    .await;
    assert_eq!(inv.status, 200);
    (product_id, warehouse_id)
}

async fn create_pending(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    product_id: &str,
    warehouse_id: &str,
    key: &str,
) -> Value {
    let created = oneshot(
        store,
        "POST",
        "/v1/orders",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": key,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201, "pending order must be created");
    serde_json::from_slice(&created.body).expect("json")
}

#[tokio::test]
async fn fixed_promotion_applies_to_pending_order_and_reapply_is_stable() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Promo Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-PROMO-001", 2000).await;
    let order = create_pending(
        &store,
        &cookie,
        vendor,
        &product_id,
        &warehouse_id,
        "promo-order-1",
    )
    .await;
    assert_eq!(order["subtotal_minor"], 2000);
    assert_eq!(order["tax_minor"], 200);
    assert_eq!(order["total_minor"], 2200);
    let order_id = order["id"].as_str().expect("order id");

    let created = oneshot(
        &store,
        "POST",
        "/v1/promotions",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor,
                "code": " save500 ",
                "kind": "fixed",
                "value": 500,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201, "promotion create must succeed");
    let promotion: Value = serde_json::from_slice(&created.body).expect("json");
    assert_eq!(promotion["code"], "SAVE500");
    let promotion_id = promotion["id"].as_str().expect("promotion id").to_owned();

    let applied = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/promotion"),
        Some(&cookie),
        Some(&json!({ "code": " save500 " }).to_string()),
    )
    .await;
    assert_eq!(applied.status, 200, "promotion apply must succeed");
    let updated: Value = serde_json::from_slice(&applied.body).expect("json");
    assert_eq!(updated["promotion_id"], promotion_id);
    assert_eq!(updated["discount_minor"], 500);
    assert_eq!(updated["tax_minor"], 200);
    assert_eq!(updated["shipping_minor"], 0);
    assert_eq!(updated["total_minor"], 1700);

    let again = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/promotion"),
        Some(&cookie),
        Some(&json!({ "code": "SAVE500" }).to_string()),
    )
    .await;
    assert_eq!(
        again.status, 200,
        "second apply of the same code must succeed"
    );
    let replay: Value = serde_json::from_slice(&again.body).expect("json");
    assert_eq!(replay["promotion_id"], promotion_id);
    assert_eq!(replay["discount_minor"], 500);
    assert_eq!(replay["total_minor"], 1700);
}
