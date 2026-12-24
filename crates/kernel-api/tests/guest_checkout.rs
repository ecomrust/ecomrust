//! Real-Postgres integration tests for unauthenticated storefront guest checkout.

mod common;

use std::collections::BTreeSet;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use storage_postgres::sqlx::{self, Row};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

const ALL_PERMS: &[&str] = &[
    "vendor.create",
    "vendor.read",
    "catalog.read",
    "catalog.write",
    "inventory.manage",
    "order.read",
    "order.write",
    "audit.read",
];

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = format!("hq-guest-{}@example.test", Uuid::now_v7().simple());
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
    assert_eq!(opened.status, 201, "bootstrap hq");

    let login = oneshot(
        store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": address, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204, "login hq");
    session_cookie(login.set_cookie.as_deref().expect("cookie"))
}

async fn create_vendor(store: &storage_postgres::PgStore, cookie: &str, name: &str) -> Uuid {
    let created = oneshot(
        store,
        "POST",
        "/v1/vendors",
        Some(cookie),
        Some(&json!({"name": name}).to_string()),
    )
    .await;
    assert_eq!(created.status, 201, "create vendor");
    let body: Value = serde_json::from_slice(&created.body).expect("vendor json");
    Uuid::parse_str(body["id"].as_str().expect("vendor id")).expect("vendor uuid")
}

async fn create_product(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    sku: &str,
    currency: &str,
    price_minor: i64,
    variants: Value,
) -> (Uuid, Vec<Uuid>) {
    let created = oneshot(
        store,
        "POST",
        "/v1/products",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": sku,
                "title": format!("Fake {sku}"),
                "currency": currency,
                "price_minor": price_minor,
                "variants": variants,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201, "create product");
    let body: Value = serde_json::from_slice(&created.body).expect("product json");
    let product_id = Uuid::parse_str(body["id"].as_str().expect("product id")).expect("uuid");
    let variant_ids = body["variants"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|v| Uuid::parse_str(v["id"].as_str().expect("variant id")).expect("uuid"))
                .collect()
        })
        .unwrap_or_default();
    (product_id, variant_ids)
}

async fn create_warehouse(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    code: &str,
) -> Uuid {
    let created = oneshot(
        store,
        "POST",
        "/v1/catalog/warehouses",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "code": code,
                "name": format!("Fake Warehouse {code}"),
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201, "create warehouse");
    let body: Value = serde_json::from_slice(&created.body).expect("warehouse json");
    Uuid::parse_str(body["id"].as_str().expect("warehouse id")).expect("uuid")
}

async fn set_stock(
    store: &storage_postgres::PgStore,
    cookie: &str,
    warehouse_id: Uuid,
    product_id: Uuid,
    on_hand: i64,
) {
    let resp = oneshot(
        store,
        "PUT",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(cookie),
        Some(&json!({"on_hand": on_hand}).to_string()),
    )
    .await;
    assert_eq!(resp.status, 200, "set inventory");
}

async fn stock_levels(
    store: &storage_postgres::PgStore,
    cookie: &str,
    warehouse_id: Uuid,
    product_id: Uuid,
) -> (i64, i64, i64) {
    let resp = oneshot(
        store,
        "GET",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(cookie),
        None,
    )
    .await;
    assert_eq!(resp.status, 200, "get inventory");
    let body: Value = serde_json::from_slice(&resp.body).expect("inventory json");
    (
        body["on_hand"].as_i64().expect("on_hand"),
        body["reserved"].as_i64().expect("reserved"),
        body["available"].as_i64().expect("available"),
    )
}

fn assert_shopper_order_keys(body: &Value) {
    let obj = body.as_object().expect("shopper order object");
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    let expected: BTreeSet<&str> = [
        "id",
        "state",
        "email",
        "vendor_id",
        "currency",
        "subtotal_minor",
        "tax_minor",
        "tax_bps",
        "total_minor",
        "lines",
    ]
    .into_iter()
    .collect();
    assert_eq!(keys, expected, "shopper order exact key set");

    let lines = obj["lines"].as_array().expect("lines array");
    let expected_line: BTreeSet<&str> = [
        "product_id",
        "variant_id",
        "quantity",
        "unit_price_minor",
        "line_subtotal_minor",
    ]
    .into_iter()
    .collect();
    for line in lines {
        let line_obj = line.as_object().expect("line object");
        let line_keys: BTreeSet<&str> = line_obj.keys().map(String::as_str).collect();
        assert_eq!(line_keys, expected_line, "shopper line exact key set");
    }
}

#[tokio::test]
async fn places_guest_order_without_session() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Guest Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-GUEST-001",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let warehouse_id = create_warehouse(&store, &cookie, vendor_id, "WH-GUEST-1").await;
    set_stock(&store, &cookie, warehouse_id, product_id, 5).await;

    let resp = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "  Shopper@Example.TEST ",
                "idempotency_key": "fake-guest-key-001",
                "lines": [
                    { "product_id": product_id, "quantity": 2 }
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(resp.status, 201, "anonymous guest checkout returns 201");
    let body: Value = serde_json::from_slice(&resp.body).expect("checkout json");
    assert_shopper_order_keys(&body);

    assert_eq!(body["email"], "shopper@example.test");
    assert_eq!(body["state"], "pending");
    assert_eq!(body["vendor_id"], vendor_id.to_string());
    assert_eq!(body["currency"], "USD");
    assert_eq!(body["subtotal_minor"], 2000);
    assert_eq!(body["tax_minor"], 200);
    assert_eq!(body["tax_bps"], 1000);
    assert_eq!(body["total_minor"], 2200);
    assert_eq!(body["lines"][0]["product_id"], product_id.to_string());
    assert!(body["lines"][0]["variant_id"].is_null());
    assert_eq!(body["lines"][0]["quantity"], 2);
    assert_eq!(body["lines"][0]["unit_price_minor"], 1000);
    assert_eq!(body["lines"][0]["line_subtotal_minor"], 2000);

    let order_id = Uuid::parse_str(body["id"].as_str().expect("order id")).expect("uuid");
    let (on_hand, reserved, available) =
        stock_levels(&store, &cookie, warehouse_id, product_id).await;
    assert_eq!((on_hand, reserved, available), (5, 2, 3));

    // Staff cookie on guest checkout is ignored and response stays shopper JSON.
    let with_cookie = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        Some(&cookie),
        Some(
            &json!({
                "email": "second@example.test",
                "idempotency_key": "fake-guest-key-002",
                "lines": [
                    { "product_id": product_id, "quantity": 1 }
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(with_cookie.status, 201);
    let with_cookie_body: Value = serde_json::from_slice(&with_cookie.body).expect("json");
    assert_shopper_order_keys(&with_cookie_body);

    // Exactly one audit row with actor guest and action order.guest_checkout, no email.
    let audit_rows = sqlx::query(
        "SELECT actor, action, subject, payload::text AS payload_text \
         FROM audit_events WHERE subject = $1 AND action = 'order.guest_checkout'",
    )
    .bind(order_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("read audit");
    assert_eq!(audit_rows.len(), 1);
    assert_eq!(audit_rows[0].get::<String, _>("actor"), "guest");
    let audit_payload: Option<String> = audit_rows[0].get("payload_text");
    assert!(
        !audit_payload
            .unwrap_or_default()
            .contains("shopper@example.test"),
        "audit row must not contain email"
    );

    // Exactly one order.placed outbox event naming the order id, no email.
    let outbox_rows = sqlx::query(
        "SELECT topic, payload::text AS payload_text \
         FROM outbox_events WHERE topic = 'order.placed' AND payload->>'order_id' = $1",
    )
    .bind(order_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("read outbox");
    assert_eq!(outbox_rows.len(), 1);
    let outbox_text = outbox_rows[0].get::<String, _>("payload_text");
    assert!(
        !outbox_text.contains("shopper@example.test"),
        "outbox payload must not contain email"
    );

    // Anonymous staff order create still returns 401.
    let staff_anon = oneshot(
        &store,
        "POST",
        "/v1/orders",
        None,
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "anon-staff-order-001",
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(staff_anon.status, 401);
}
