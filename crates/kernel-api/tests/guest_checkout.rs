//! Real-Postgres integration tests for unauthenticated storefront guest checkout.

mod common;

use std::collections::BTreeSet;

use common::{
    migrated_store, oneshot, oneshot_bootstrap, oneshot_with_guest_email, session_cookie,
};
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
        "tax_lines",
        "total_minor",
        "ship_to_state_code",
        "tax_provider",
        "payment_provider",
        "provider_order_id",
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
        "tax_minor",
        "cgst_minor",
        "sgst_minor",
        "utgst_minor",
        "igst_minor",
        "hsn_code",
        "tax_rate_bps",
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

async fn count_rows(store: &storage_postgres::PgStore, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) AS n FROM {table}");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_one(store.pool())
        .await
        .expect("count rows")
        .get::<i64, _>("n")
}

#[tokio::test]
async fn rejects_invalid_bodies() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Invalid Body Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-INVALID-001",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let warehouse_id = create_warehouse(&store, &cookie, vendor_id, "WH-INV-1").await;
    set_stock(&store, &cookie, warehouse_id, product_id, 50).await;

    let over_email = format!("{}@example.test", "a".repeat(242));
    assert_eq!(over_email.len(), 255);
    let non_ascii_email = "shöpper@example.test";
    let over_key = "k".repeat(201);
    let ctrl_key = "bad\nkey";
    let lines_101: Vec<Value> = (0..101)
        .map(|_| json!({"product_id": product_id, "quantity": 1}))
        .collect();

    let cases_400: Vec<(&str, Value, Option<&str>)> = vec![
        (
            "empty email",
            json!({"email": "", "idempotency_key": "k1", "lines": [{"product_id": product_id, "quantity": 1}]}),
            None,
        ),
        (
            "spaces email",
            json!({"email": "   ", "idempotency_key": "k2", "lines": [{"product_id": product_id, "quantity": 1}]}),
            None,
        ),
        (
            "no at sign",
            json!({"email": "no-at-sign", "idempotency_key": "k3", "lines": [{"product_id": product_id, "quantity": 1}]}),
            Some("no-at-sign"),
        ),
        (
            "missing local",
            json!({"email": "@example.test", "idempotency_key": "k4", "lines": [{"product_id": product_id, "quantity": 1}]}),
            Some("@example.test"),
        ),
        (
            "missing domain",
            json!({"email": "shopper@", "idempotency_key": "k5", "lines": [{"product_id": product_id, "quantity": 1}]}),
            Some("shopper@"),
        ),
        (
            "email 255 chars",
            json!({"email": over_email, "idempotency_key": "k6", "lines": [{"product_id": product_id, "quantity": 1}]}),
            Some(&over_email),
        ),
        (
            "non-ascii email",
            json!({"email": non_ascii_email, "idempotency_key": "k7", "lines": [{"product_id": product_id, "quantity": 1}]}),
            Some(non_ascii_email),
        ),
        (
            "empty key",
            json!({"email": "ok@example.test", "idempotency_key": "", "lines": [{"product_id": product_id, "quantity": 1}]}),
            None,
        ),
        (
            "spaces key",
            json!({"email": "ok@example.test", "idempotency_key": "   ", "lines": [{"product_id": product_id, "quantity": 1}]}),
            None,
        ),
        (
            "key 201 chars",
            json!({"email": "ok@example.test", "idempotency_key": over_key, "lines": [{"product_id": product_id, "quantity": 1}]}),
            Some(&over_key),
        ),
        (
            "control char key",
            json!({"email": "ok@example.test", "idempotency_key": ctrl_key, "lines": [{"product_id": product_id, "quantity": 1}]}),
            Some(ctrl_key),
        ),
        (
            "empty lines",
            json!({"email": "ok@example.test", "idempotency_key": "k12", "lines": []}),
            None,
        ),
        (
            "quantity zero",
            json!({"email": "ok@example.test", "idempotency_key": "k13", "lines": [{"product_id": product_id, "quantity": 0}]}),
            None,
        ),
        (
            "quantity negative",
            json!({"email": "ok@example.test", "idempotency_key": "k14", "lines": [{"product_id": product_id, "quantity": -1}]}),
            None,
        ),
        (
            "101 lines",
            json!({"email": "ok@example.test", "idempotency_key": "k15", "lines": lines_101}),
            None,
        ),
    ];

    for (label, payload, secret_echo) in cases_400 {
        let resp = oneshot(
            &store,
            "POST",
            "/v1/store/checkout",
            None,
            Some(&payload.to_string()),
        )
        .await;
        assert_eq!(resp.status, 400, "400 case: {label}");
        let body_text = String::from_utf8_lossy(&resp.body);
        if let Some(needle) = secret_echo {
            assert!(
                !body_text.contains(needle),
                "400 body for {label} must not echo submitted value"
            );
        }
    }

    let cases_422: Vec<(&str, Value)> = vec![
        (
            "top-level warehouse_id",
            json!({"email": "ok@example.test", "idempotency_key": "u1", "warehouse_id": warehouse_id, "lines": [{"product_id": product_id, "quantity": 1}]}),
        ),
        (
            "top-level vendor_id",
            json!({"email": "ok@example.test", "idempotency_key": "u2", "vendor_id": vendor_id, "lines": [{"product_id": product_id, "quantity": 1}]}),
        ),
        (
            "top-level tax_bps",
            json!({"email": "ok@example.test", "idempotency_key": "u3", "tax_bps": 500, "lines": [{"product_id": product_id, "quantity": 1}]}),
        ),
        (
            "top-level promotion_code",
            json!({"email": "ok@example.test", "idempotency_key": "u4", "promotion_code": "SAVE10", "lines": [{"product_id": product_id, "quantity": 1}]}),
        ),
        (
            "top-level shipping_method",
            json!({"email": "ok@example.test", "idempotency_key": "u5", "shipping_method": "STD", "lines": [{"product_id": product_id, "quantity": 1}]}),
        ),
        (
            "line-level warehouse_id",
            json!({"email": "ok@example.test", "idempotency_key": "u6", "lines": [{"product_id": product_id, "quantity": 1, "warehouse_id": warehouse_id}]}),
        ),
        (
            "missing email",
            json!({"idempotency_key": "u7", "lines": [{"product_id": product_id, "quantity": 1}]}),
        ),
        (
            "missing idempotency_key",
            json!({"email": "ok@example.test", "lines": [{"product_id": product_id, "quantity": 1}]}),
        ),
        (
            "missing lines",
            json!({"email": "ok@example.test", "idempotency_key": "u9"}),
        ),
        (
            "null lines",
            json!({"email": "ok@example.test", "idempotency_key": "u10", "lines": null}),
        ),
    ];

    for (label, payload) in cases_422 {
        let resp = oneshot(
            &store,
            "POST",
            "/v1/store/checkout",
            None,
            Some(&payload.to_string()),
        )
        .await;
        assert_eq!(resp.status, 422, "422 case: {label}");
    }

    assert_eq!(count_rows(&store, "orders").await, 0);
    assert_eq!(
        stock_levels(&store, &cookie, warehouse_id, product_id)
            .await
            .1,
        0
    );

    // Exact boundary cases: 254-char email and 200-char idempotency key succeed with 201.
    let exact_email = format!("{}@example.test", "b".repeat(241));
    assert_eq!(exact_email.len(), 254);
    let exact_key = "k".repeat(200);
    let ok = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": exact_email,
                "idempotency_key": exact_key,
                "lines": [{"product_id": product_id, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(ok.status, 201, "exact boundary email and key succeed");
    assert_eq!(count_rows(&store, "orders").await, 1);
    assert_eq!(
        stock_levels(&store, &cookie, warehouse_id, product_id)
            .await
            .1,
        1
    );
}

#[tokio::test]
async fn hidden_rows_return_empty_404() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_a = create_vendor(&store, &cookie, "Fake Hidden Vendor A").await;
    let vendor_b = create_vendor(&store, &cookie, "Fake Hidden Vendor B").await;

    let (active_a, variants_a) = create_product(
        &store,
        &cookie,
        vendor_a,
        "SKU-HID-ACT-A",
        "USD",
        1000,
        json!([
            {"sku": "SKU-HID-ACT-A-M", "size": "M", "color": "Black", "price_minor": 1100},
            {"sku": "SKU-HID-ACT-A-L", "size": "L", "color": "White", "price_minor": 1200}
        ]),
    )
    .await;
    let (inactive_a, _) = create_product(
        &store,
        &cookie,
        vendor_a,
        "SKU-HID-INACT-A",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let (other_prod_b, variants_b) = create_product(
        &store,
        &cookie,
        vendor_b,
        "SKU-HID-OTHER-B",
        "EUR",
        1500,
        json!([{"sku": "SKU-HID-OTHER-B-S", "size": "S", "color": "Red", "price_minor": 1600}]),
    )
    .await;
    let (inactive_b, _) = create_product(
        &store,
        &cookie,
        vendor_b,
        "SKU-HID-INACT-B",
        "EUR",
        1500,
        json!([]),
    )
    .await;

    // Deactivate products and one variant directly in Postgres for test setup.
    sqlx::query("UPDATE products SET active = false WHERE id IN ($1, $2)")
        .bind(inactive_a)
        .bind(inactive_b)
        .execute(store.pool())
        .await
        .expect("hide products");
    let inactive_variant_a = variants_a[1];
    sqlx::query("UPDATE product_variants SET active = false WHERE id = $1")
        .bind(inactive_variant_a)
        .execute(store.pool())
        .await
        .expect("hide variant");

    let wh_a = create_warehouse(&store, &cookie, vendor_a, "WH-HID-A").await;
    let wh_b = create_warehouse(&store, &cookie, vendor_b, "WH-HID-B").await;
    set_stock(&store, &cookie, wh_a, active_a, 10).await;
    set_stock(&store, &cookie, wh_b, other_prod_b, 10).await;

    let random_product = Uuid::now_v7();
    let foreign_variant = variants_b[0];

    let cases: Vec<(&str, Value)> = vec![
        (
            "random product",
            json!([{"product_id": random_product, "quantity": 1}]),
        ),
        (
            "inactive product",
            json!([{"product_id": inactive_a, "quantity": 1}]),
        ),
        (
            "inactive variant",
            json!([{"product_id": active_a, "variant_id": inactive_variant_a, "quantity": 1}]),
        ),
        (
            "variant of another product",
            json!([{"product_id": active_a, "variant_id": foreign_variant, "quantity": 1}]),
        ),
        (
            "hidden second line after valid",
            json!([
                {"product_id": active_a, "quantity": 1},
                {"product_id": inactive_a, "quantity": 1}
            ]),
        ),
        (
            "hidden second line from other vendor and currency",
            json!([
                {"product_id": active_a, "quantity": 1},
                {"product_id": inactive_b, "quantity": 1}
            ]),
        ),
    ];

    let mut bodies: Vec<Vec<u8>> = Vec::new();
    for (idx, (label, lines)) in cases.into_iter().enumerate() {
        let resp = oneshot(
            &store,
            "POST",
            "/v1/store/checkout",
            None,
            Some(
                &json!({
                    "email": "shopper@example.test",
                    "idempotency_key": format!("hidden-key-{idx}"),
                    "lines": lines,
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(resp.status, 404, "hidden case {label} must return 404");
        assert!(
            resp.body.is_empty(),
            "hidden case {label} must have empty body"
        );
        bodies.push(resp.body);
    }
    for body in &bodies[1..] {
        assert_eq!(body, &bodies[0], "all hidden 404 bodies must be identical");
    }

    assert_eq!(count_rows(&store, "orders").await, 0);
    assert_eq!(stock_levels(&store, &cookie, wh_a, active_a).await.1, 0);
    assert_eq!(stock_levels(&store, &cookie, wh_b, other_prod_b).await.1, 0);
}

#[tokio::test]
async fn rejects_mixed_vendor_and_currency() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_a = create_vendor(&store, &cookie, "Fake Mix Vendor A").await;
    let vendor_b = create_vendor(&store, &cookie, "Fake Mix Vendor B").await;

    let (prod_a_usd, _) = create_product(
        &store,
        &cookie,
        vendor_a,
        "SKU-MIX-A-USD",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let (prod_a_eur, _) = create_product(
        &store,
        &cookie,
        vendor_a,
        "SKU-MIX-A-EUR",
        "EUR",
        1000,
        json!([]),
    )
    .await;
    let (prod_b_usd, _) = create_product(
        &store,
        &cookie,
        vendor_b,
        "SKU-MIX-B-USD",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let (prod_b_eur, _) = create_product(
        &store,
        &cookie,
        vendor_b,
        "SKU-MIX-B-EUR",
        "EUR",
        1000,
        json!([]),
    )
    .await;

    let wh_a = create_warehouse(&store, &cookie, vendor_a, "WH-MIX-A").await;
    let wh_b = create_warehouse(&store, &cookie, vendor_b, "WH-MIX-B").await;
    set_stock(&store, &cookie, wh_a, prod_a_usd, 10).await;
    set_stock(&store, &cookie, wh_a, prod_a_eur, 10).await;
    set_stock(&store, &cookie, wh_b, prod_b_usd, 10).await;
    set_stock(&store, &cookie, wh_b, prod_b_eur, 10).await;

    let cases = [
        ("mixed vendor", prod_a_usd, prod_b_usd),
        ("mixed currency", prod_a_usd, prod_a_eur),
        ("mixed both", prod_a_usd, prod_b_eur),
    ];

    for (idx, (label, p1, p2)) in cases.into_iter().enumerate() {
        let resp = oneshot(
            &store,
            "POST",
            "/v1/store/checkout",
            None,
            Some(
                &json!({
                    "email": "shopper@example.test",
                    "idempotency_key": format!("mix-key-{idx}"),
                    "lines": [
                        {"product_id": p1, "quantity": 1},
                        {"product_id": p2, "quantity": 1}
                    ]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(resp.status, 422, "{label} must return 422");
        let text = String::from_utf8_lossy(&resp.body);
        assert!(!text.contains(&vendor_a.to_string()));
        assert!(!text.contains(&vendor_b.to_string()));
        assert!(!text.contains(&p1.to_string()));
        assert!(!text.contains(&p2.to_string()));
    }

    assert_eq!(count_rows(&store, "orders").await, 0);
    assert_eq!(stock_levels(&store, &cookie, wh_a, prod_a_usd).await.1, 0);
    assert_eq!(stock_levels(&store, &cookie, wh_a, prod_a_eur).await.1, 0);
    assert_eq!(stock_levels(&store, &cookie, wh_b, prod_b_usd).await.1, 0);
    assert_eq!(stock_levels(&store, &cookie, wh_b, prod_b_eur).await.1, 0);
}

#[tokio::test]
async fn reserves_lines_and_creates_pending_order() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Multi Vendor").await;
    // Create lower-id product first, then higher-id product so request order puts higher-id first.
    let (prod_low, variants_low) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-MULTI-LOW",
        "USD",
        1000,
        json!([
            {"sku": "SKU-MULTI-LOW-S", "size": "S", "color": "Blue", "price_minor": 1500},
            {"sku": "SKU-MULTI-LOW-M", "size": "M", "color": "Green"}
        ]),
    )
    .await;
    let (prod_high, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-MULTI-HIGH",
        "USD",
        2000,
        json!([]),
    )
    .await;
    assert!(prod_high > prod_low, "UUIDv7 second product has higher id");

    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-MULTI-1").await;
    set_stock(&store, &cookie, wh_id, prod_low, 10).await;
    set_stock(&store, &cookie, wh_id, prod_high, 5).await;

    // 4-line cart: high product (qty 2), priced variant of low (qty 1), unpriced variant of low (qty 2), repeat high product (qty 3 -> exact available 5!).
    let resp = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "multi@example.test",
                "idempotency_key": "multi-cart-001",
                "lines": [
                    {"product_id": prod_high, "quantity": 2},
                    {"product_id": prod_low, "variant_id": variants_low[0], "quantity": 1},
                    {"product_id": prod_low, "variant_id": variants_low[1], "quantity": 2},
                    {"product_id": prod_high, "quantity": 3}
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(resp.status, 201, "4-line cart returns 201");
    let body: Value = serde_json::from_slice(&resp.body).expect("json");
    assert_shopper_order_keys(&body);

    // Line subtotals: 2*2000=4000, 1*1500=1500, 2*1000=2000, 3*2000=6000 => subtotal 13500, tax 1350, total 14850.
    assert_eq!(body["subtotal_minor"], 13500);
    assert_eq!(body["tax_minor"], 1350);
    assert_eq!(body["tax_bps"], 1000);
    assert_eq!(body["total_minor"], 14850);
    assert_eq!(body["state"], "pending");

    let lines = body["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["product_id"], prod_high.to_string());
    assert_eq!(lines[0]["quantity"], 2);
    assert_eq!(lines[0]["unit_price_minor"], 2000);
    assert_eq!(lines[0]["line_subtotal_minor"], 4000);
    assert_eq!(lines[1]["product_id"], prod_low.to_string());
    assert_eq!(lines[1]["variant_id"], variants_low[0].to_string());
    assert_eq!(lines[1]["unit_price_minor"], 1500);
    assert_eq!(lines[2]["product_id"], prod_low.to_string());
    assert_eq!(lines[2]["variant_id"], variants_low[1].to_string());
    assert_eq!(lines[2]["unit_price_minor"], 1000);
    assert_eq!(lines[3]["product_id"], prod_high.to_string());
    assert_eq!(lines[3]["quantity"], 3);
    assert_eq!(lines[3]["line_subtotal_minor"], 6000);

    // Reserved stock equals ordered quantity per product (prod_high exact available = 5!).
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, prod_high).await,
        (5, 5, 0)
    );
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, prod_low).await,
        (10, 3, 7)
    );

    // Verify stored order DB invariants: multi-line has NULL legacy scalars, pending, shipping=0, discount=0, no payment_ref.
    let order_id = Uuid::parse_str(body["id"].as_str().expect("id")).expect("uuid");
    let order_db = sqlx::query(
        "SELECT state, payment_ref, shipping_minor, discount_minor, \
                warehouse_id, product_id, quantity, reservation_id \
         FROM orders WHERE id = $1",
    )
    .bind(order_id)
    .fetch_one(store.pool())
    .await
    .expect("read order db");
    assert_eq!(order_db.get::<String, _>("state"), "pending");
    assert_eq!(order_db.get::<Option<String>, _>("payment_ref"), None);
    assert_eq!(order_db.get::<i64, _>("shipping_minor"), 0);
    assert_eq!(order_db.get::<i64, _>("discount_minor"), 0);
    assert_eq!(order_db.get::<Option<Uuid>, _>("warehouse_id"), None);
    assert_eq!(order_db.get::<Option<Uuid>, _>("product_id"), None);
    assert_eq!(order_db.get::<Option<i64>, _>("quantity"), None);
    assert_eq!(order_db.get::<Option<Uuid>, _>("reservation_id"), None);

    // Each line has its own active reservation expiring ~24h from now.
    let res_rows = sqlx::query(
        "SELECT r.id, r.status, EXTRACT(EPOCH FROM (r.expires_at - NOW()))::bigint AS ttl_secs \
         FROM order_lines l JOIN stock_reservations r ON r.id = l.reservation_id \
         WHERE l.order_id = $1",
    )
    .bind(order_id)
    .fetch_all(store.pool())
    .await
    .expect("read line reservations");
    assert_eq!(res_rows.len(), 4);
    let distinct_res: BTreeSet<Uuid> = res_rows.iter().map(|r| r.get("id")).collect();
    assert_eq!(distinct_res.len(), 4);
    for row in &res_rows {
        assert_eq!(row.get::<String, _>("status"), "active");
        let ttl: i64 = row.get("ttl_secs");
        assert!(
            (86_000..=86_500).contains(&ttl),
            "reservation ttl ~24h, got {ttl}"
        );
    }

    // Outbox event has line_count == 4 and no email; audit has 1 row and no email.
    let outbox = sqlx::query(
        "SELECT payload, payload::text AS raw FROM outbox_events \
         WHERE topic = 'order.placed' AND payload->>'order_id' = $1",
    )
    .bind(order_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("outbox");
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].get::<Value, _>("payload")["line_count"], 4);
    assert!(
        !outbox[0]
            .get::<String, _>("raw")
            .contains("multi@example.test")
    );

    let audits = sqlx::query(
        "SELECT payload::text AS raw FROM audit_events \
         WHERE subject = $1 AND action = 'order.guest_checkout'",
    )
    .bind(order_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("audit");
    assert_eq!(audits.len(), 1);
    assert!(
        !audits[0]
            .get::<Option<String>, _>("raw")
            .unwrap_or_default()
            .contains("multi@example.test")
    );

    // A one-line order populates all four legacy scalars.
    set_stock(&store, &cookie, wh_id, prod_low, 120).await;
    let one_line = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "one@example.test",
                "idempotency_key": "one-line-legacy-001",
                "lines": [{"product_id": prod_low, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(one_line.status, 201);
    let one_body: Value = serde_json::from_slice(&one_line.body).expect("json");
    let one_id = Uuid::parse_str(one_body["id"].as_str().expect("id")).expect("uuid");
    let one_db = sqlx::query(
        "SELECT warehouse_id, product_id, quantity, reservation_id FROM orders WHERE id = $1",
    )
    .bind(one_id)
    .fetch_one(store.pool())
    .await
    .expect("read one-line order");
    assert!(one_db.get::<Option<Uuid>, _>("warehouse_id").is_some());
    assert_eq!(one_db.get::<Option<Uuid>, _>("product_id"), Some(prod_low));
    assert_eq!(one_db.get::<Option<i64>, _>("quantity"), Some(1));
    assert!(one_db.get::<Option<Uuid>, _>("reservation_id").is_some());

    // A cart of exactly 100 lines succeeds.
    let lines_100: Vec<Value> = (0..100)
        .map(|_| json!({"product_id": prod_low, "quantity": 1}))
        .collect();
    let max_resp = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "hundred@example.test",
                "idempotency_key": "max-lines-100",
                "lines": lines_100
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(max_resp.status, 201, "100-line cart succeeds");
    let max_body: Value = serde_json::from_slice(&max_resp.body).expect("json");
    assert_eq!(max_body["lines"].as_array().expect("lines").len(), 100);
}

#[tokio::test]
async fn insufficient_stock_rolls_back_all() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Rollback Vendor").await;
    let (prod_ok, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-RB-OK",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let (prod_short, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-RB-SHORT",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-RB-1").await;
    set_stock(&store, &cookie, wh_id, prod_ok, 10).await;
    set_stock(&store, &cookie, wh_id, prod_short, 1).await;

    let orders_before = count_rows(&store, "orders").await;
    let lines_before = count_rows(&store, "order_lines").await;
    let res_before = count_rows(&store, "stock_reservations").await;
    let outbox_before = count_rows(&store, "outbox_events").await;
    let audit_before = count_rows(&store, "audit_events").await;

    let resp = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "short@example.test",
                "idempotency_key": "short-cart-001",
                "lines": [
                    {"product_id": prod_ok, "quantity": 4},
                    {"product_id": prod_short, "quantity": 2}
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(resp.status, 409);

    assert_eq!(
        stock_levels(&store, &cookie, wh_id, prod_ok).await,
        (10, 0, 10)
    );
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, prod_short).await,
        (1, 0, 1)
    );
    assert_eq!(count_rows(&store, "orders").await, orders_before);
    assert_eq!(count_rows(&store, "order_lines").await, lines_before);
    assert_eq!(count_rows(&store, "stock_reservations").await, res_before);
    assert_eq!(count_rows(&store, "outbox_events").await, outbox_before);
    assert_eq!(count_rows(&store, "audit_events").await, audit_before);

    // Quantity i64::MAX also returns 409 and changes nothing.
    let huge = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "short@example.test",
                "idempotency_key": "short-cart-max",
                "lines": [
                    {"product_id": prod_ok, "quantity": i64::MAX}
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(huge.status, 409);
    assert_eq!(count_rows(&store, "orders").await, orders_before);
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, prod_ok).await,
        (10, 0, 10)
    );
}

#[tokio::test]
async fn chooses_warehouse_with_stock() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_a = create_vendor(&store, &cookie, "Fake Wh Choice Vendor A").await;
    let vendor_b = create_vendor(&store, &cookie, "Fake Wh Choice Vendor B").await;

    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_a,
        "SKU-WH-CHOICE",
        "USD",
        1000,
        json!([]),
    )
    .await;

    // Create two warehouses for vendor A; code order puts WH-A first so greatest-available must pick WH-B.
    let wh_a = create_warehouse(&store, &cookie, vendor_a, "WH-A-CHOICE").await;
    let wh_b = create_warehouse(&store, &cookie, vendor_a, "WH-B-CHOICE").await;
    let wh_other = create_warehouse(&store, &cookie, vendor_b, "WH-OTHER-VENDOR").await;

    set_stock(&store, &cookie, wh_a, product_id, 3).await;
    set_stock(&store, &cookie, wh_b, product_id, 8).await;
    set_stock(&store, &cookie, wh_other, product_id, 50).await;

    // Greatest available stock (WH-B with 8, ignoring other vendor's 50) wins.
    let first = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "whchoice@example.test",
                "idempotency_key": "wh-choice-greatest",
                "lines": [{"product_id": product_id, "quantity": 2}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(first.status, 201);
    let body: Value = serde_json::from_slice(&first.body).expect("json");
    assert_shopper_order_keys(&body);
    assert_eq!(
        stock_levels(&store, &cookie, wh_b, product_id).await,
        (8, 2, 6)
    );
    assert_eq!(
        stock_levels(&store, &cookie, wh_a, product_id).await,
        (3, 0, 3)
    );
    assert_eq!(
        stock_levels(&store, &cookie, wh_other, product_id).await,
        (50, 0, 50)
    );

    // Equal available stock tie: both vendor A warehouses at available 5 -> lowest warehouse_id wins.
    set_stock(&store, &cookie, wh_a, product_id, 5).await;
    set_stock(&store, &cookie, wh_b, product_id, 7).await; // on_hand 7 - reserved 2 = available 5
    let lower_wh = wh_a.min(wh_b);
    let higher_wh = wh_a.max(wh_b);
    let lower_before = stock_levels(&store, &cookie, lower_wh, product_id).await.1;
    let higher_before = stock_levels(&store, &cookie, higher_wh, product_id).await.1;

    let tie = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "whchoice@example.test",
                "idempotency_key": "wh-choice-tie",
                "lines": [{"product_id": product_id, "quantity": 2}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(tie.status, 201);
    assert_eq!(
        stock_levels(&store, &cookie, lower_wh, product_id).await.1,
        lower_before + 2
    );
    assert_eq!(
        stock_levels(&store, &cookie, higher_wh, product_id).await.1,
        higher_before
    );
    assert_eq!(
        stock_levels(&store, &cookie, wh_other, product_id).await.1,
        0
    );

    // Body naming warehouse_id is still rejected with 422 and reserves nothing.
    let lower_after = stock_levels(&store, &cookie, lower_wh, product_id).await.1;
    let higher_after = stock_levels(&store, &cookie, higher_wh, product_id).await.1;
    let rejected = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "whchoice@example.test",
                "idempotency_key": "wh-choice-reject-body",
                "warehouse_id": wh_a,
                "lines": [{"product_id": product_id, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(rejected.status, 422);
    assert_eq!(
        stock_levels(&store, &cookie, lower_wh, product_id).await.1,
        lower_after
    );
    assert_eq!(
        stock_levels(&store, &cookie, higher_wh, product_id).await.1,
        higher_after
    );
}

#[tokio::test]
async fn falls_through_when_best_warehouse_loses() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Fallthrough Vendor").await;
    let (prod_1, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-FT-1",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let (prod_2, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-FT-2",
        "USD",
        2000,
        json!([]),
    )
    .await;

    let wh_a = create_warehouse(&store, &cookie, vendor_id, "WH-FT-A").await;
    let wh_b = create_warehouse(&store, &cookie, vendor_id, "WH-FT-B").await;
    set_stock(&store, &cookie, wh_a, prod_1, 4).await;
    set_stock(&store, &cookie, wh_b, prod_1, 8).await;

    // Reserve down the preferred warehouse (WH-B) via staff inventory reserve route so only WH-A covers qty 3.
    let staff_res = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": wh_b,
                "product_id": prod_1,
                "quantity": 6,
                "idempotency_key": "staff-drain-wh-b",
                "ttl_seconds": 3600
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(staff_res.status, 201, "staff reservation succeeds");

    let checkout_ok = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "fallthrough@example.test",
                "idempotency_key": "ft-fallback-ok",
                "lines": [{"product_id": prod_1, "quantity": 3}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(checkout_ok.status, 201);
    assert_eq!(stock_levels(&store, &cookie, wh_a, prod_1).await, (4, 3, 1));
    assert_eq!(stock_levels(&store, &cookie, wh_b, prod_1).await, (8, 6, 2));

    // When neither warehouse covers qty 3 (WH-A has 1, WH-B has 2 -> never split), return 409.
    let orders_before = count_rows(&store, "orders").await;
    let no_split = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "fallthrough@example.test",
                "idempotency_key": "ft-no-split",
                "lines": [{"product_id": prod_1, "quantity": 3}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(no_split.status, 409);
    let err_text = String::from_utf8_lossy(&no_split.body);
    assert!(!err_text.contains(&wh_a.to_string()));
    assert!(!err_text.contains(&wh_b.to_string()));
    assert_eq!(stock_levels(&store, &cookie, wh_a, prod_1).await, (4, 3, 1));
    assert_eq!(stock_levels(&store, &cookie, wh_b, prod_1).await, (8, 6, 2));
    assert_eq!(count_rows(&store, "orders").await, orders_before);

    // Two-line cart may reserve line 1 in WH-A and line 2 in WH-B without splitting either line.
    set_stock(&store, &cookie, wh_a, prod_1, 8).await; // available 5
    set_stock(&store, &cookie, wh_b, prod_1, 6).await; // available 0
    set_stock(&store, &cookie, wh_a, prod_2, 0).await; // available 0
    set_stock(&store, &cookie, wh_b, prod_2, 5).await; // available 5
    let split_lines = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "fallthrough@example.test",
                "idempotency_key": "ft-two-warehouses",
                "lines": [
                    {"product_id": prod_1, "quantity": 2},
                    {"product_id": prod_2, "quantity": 2}
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(split_lines.status, 201);
    let split_body: Value = serde_json::from_slice(&split_lines.body).expect("json");
    let split_order_id = Uuid::parse_str(split_body["id"].as_str().expect("id")).expect("uuid");
    let line_whs = sqlx::query(
        "SELECT product_id, warehouse_id FROM order_lines WHERE order_id = $1 ORDER BY id",
    )
    .bind(split_order_id)
    .fetch_all(store.pool())
    .await
    .expect("read line warehouses");
    assert_eq!(line_whs.len(), 2);
    assert_eq!(line_whs[0].get::<Uuid, _>("warehouse_id"), wh_a);
    assert_eq!(line_whs[1].get::<Uuid, _>("warehouse_id"), wh_b);

    // Two lines of same product (qty 2 + qty 2 = 4) when only available 3 remains -> 409, reserved unchanged.
    assert_eq!(stock_levels(&store, &cookie, wh_a, prod_1).await, (8, 5, 3));
    let oversell = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "fallthrough@example.test",
                "idempotency_key": "ft-same-prod-short",
                "lines": [
                    {"product_id": prod_1, "quantity": 2},
                    {"product_id": prod_1, "quantity": 2}
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(oversell.status, 409);
    assert_eq!(stock_levels(&store, &cookie, wh_a, prod_1).await, (8, 5, 3));

    // Same two lines (qty 2 + qty 2 = 4) with available 5 -> both succeed, reserved increases by 4.
    set_stock(&store, &cookie, wh_a, prod_1, 10).await; // on_hand 10 - reserved 5 = available 5
    let same_prod_ok = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "fallthrough@example.test",
                "idempotency_key": "ft-same-prod-ok",
                "lines": [
                    {"product_id": prod_1, "quantity": 2},
                    {"product_id": prod_1, "quantity": 2}
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(same_prod_ok.status, 201);
    assert_eq!(
        stock_levels(&store, &cookie, wh_a, prod_1).await,
        (10, 9, 1)
    );
}

#[tokio::test]
async fn replays_same_key_and_email() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Replay Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-REPLAY-1",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-REPLAY-1").await;
    set_stock(&store, &cookie, wh_id, product_id, 5).await;

    let first = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "replay@example.test",
                "idempotency_key": "guest-replay-key-1",
                "lines": [{"product_id": product_id, "quantity": 2}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(first.status, 201);
    let first_body: Value = serde_json::from_slice(&first.body).expect("json");
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, product_id).await,
        (5, 2, 3)
    );

    // Repeat with differently cased email + whitespace returns 200 and identical body without reserving again.
    let second = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "  REPLAY@Example.TEST ",
                "idempotency_key": "guest-replay-key-1",
                "lines": [{"product_id": product_id, "quantity": 2}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(second.status, 200);
    let second_body: Value = serde_json::from_slice(&second.body).expect("json");
    assert_eq!(second_body, first_body);
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, product_id).await,
        (5, 2, 3)
    );
    assert_eq!(count_rows(&store, "orders").await, 1);

    // Deactivate the product and drain remaining stock; replay still returns 200 and the original order.
    sqlx::query("UPDATE products SET active = false WHERE id = $1")
        .bind(product_id)
        .execute(store.pool())
        .await
        .expect("deactivate product");
    set_stock(&store, &cookie, wh_id, product_id, 2).await;

    let after_hide = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "replay@example.test",
                "idempotency_key": "guest-replay-key-1",
                "lines": [{"product_id": product_id, "quantity": 2}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(after_hide.status, 200);
    let after_hide_body: Value = serde_json::from_slice(&after_hide.body).expect("json");
    assert_eq!(after_hide_body["id"], first_body["id"]);

    // Repeat with different line quantity still returns 200 and the original order lines unchanged.
    let diff_lines = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "replay@example.test",
                "idempotency_key": "guest-replay-key-1",
                "lines": [{"product_id": product_id, "quantity": 9}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(diff_lines.status, 200);
    let diff_body: Value = serde_json::from_slice(&diff_lines.body).expect("json");
    assert_eq!(diff_body, first_body);
    assert_eq!(diff_body["lines"][0]["quantity"], 2);
}

#[tokio::test]
async fn conflicts_on_foreign_key_use() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Foreign Key Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-FOREIGN-1",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-FOREIGN-1").await;
    set_stock(&store, &cookie, wh_id, product_id, 10).await;

    let placed = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "alice@example.test",
                "idempotency_key": "shared-guest-key-01",
                "lines": [{"product_id": product_id, "quantity": 2}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(placed.status, 201);
    let placed_body: Value = serde_json::from_slice(&placed.body).expect("json");
    let guest_order_id = placed_body["id"].as_str().expect("id");

    // Same key with a different email returns 409 without order id or email, and reserves nothing.
    let other_email = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "bob@example.test",
                "idempotency_key": "shared-guest-key-01",
                "lines": [{"product_id": product_id, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(other_email.status, 409);
    let other_text = String::from_utf8_lossy(&other_email.body);
    assert!(!other_text.contains(guest_order_id));
    assert!(!other_text.contains("alice@example.test"));
    assert!(!other_text.contains("bob@example.test"));
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, product_id).await,
        (10, 2, 8)
    );

    // Create a staff order, then attempt guest checkout with that staff idempotency key -> 409, no order id.
    let staff_order = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": wh_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "staff-owned-key-01"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(staff_order.status, 201);
    let staff_body: Value = serde_json::from_slice(&staff_order.body).expect("json");
    let staff_order_id = staff_body["id"].as_str().expect("staff order id");

    let guest_reusing_staff = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "alice@example.test",
                "idempotency_key": "staff-owned-key-01",
                "lines": [{"product_id": product_id, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(guest_reusing_staff.status, 409);
    let reuse_text = String::from_utf8_lossy(&guest_reusing_staff.body);
    assert!(!reuse_text.contains(staff_order_id));
    assert_eq!(
        stock_levels(&store, &cookie, wh_id, product_id).await,
        (10, 3, 7)
    );
}

#[tokio::test]
async fn staff_create_conflicts_on_guest_key() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Staff Conflict Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-STAFF-CONFLICT",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-STAFF-CONFLICT").await;
    set_stock(&store, &cookie, wh_id, product_id, 10).await;

    let guest = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "guest-owner@example.test",
                "idempotency_key": "guest-owned-key-99",
                "lines": [{"product_id": product_id, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(guest.status, 201);
    let guest_body: Value = serde_json::from_slice(&guest.body).expect("json");
    let guest_order_id = guest_body["id"].as_str().expect("id");

    // Staff POST /v1/orders with the guest key returns 409 and does not return the guest order.
    let staff_order = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": wh_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "guest-owned-key-99"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(staff_order.status, 409);
    let staff_order_text = String::from_utf8_lossy(&staff_order.body);
    assert!(!staff_order_text.contains(guest_order_id));

    // Staff POST /v1/order-drafts with the guest key also returns 409 and does not return the guest order.
    let staff_draft = oneshot(
        &store,
        "POST",
        "/v1/order-drafts",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "idempotency_key": "guest-owned-key-99"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(staff_draft.status, 409);
    let staff_draft_text = String::from_utf8_lossy(&staff_draft.body);
    assert!(!staff_draft_text.contains(guest_order_id));

    // GET /v1/orders still holds only the single original guest order.
    let list = oneshot(&store, "GET", "/v1/orders", Some(&cookie), None).await;
    assert_eq!(list.status, 200);
    let list_body: Value = serde_json::from_slice(&list.body).expect("list json");
    assert_eq!(
        list_body["orders"].as_array().expect("orders array").len(),
        1
    );

    // Staff replay of a staff-created order still returns 200 with that staff order.
    let s1 = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": wh_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "staff-replay-ok-01"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(s1.status, 201);
    let s1_body: Value = serde_json::from_slice(&s1.body).expect("json");
    let s2 = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": wh_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "staff-replay-ok-01"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(s2.status, 200);
    let s2_body: Value = serde_json::from_slice(&s2.body).expect("json");
    assert_eq!(s2_body["id"], s1_body["id"]);
}

#[tokio::test]
async fn concurrent_same_key_creates_one_order() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Concurrent Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-CONC-1",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-CONC-1").await;

    for round in 0..5_i64 {
        // Exact stock for this round: on_hand = already_reserved + 2 so only one reservation fits.
        let already_reserved = round * 2;
        set_stock(&store, &cookie, wh_id, product_id, already_reserved + 2).await;

        let key = format!("concurrent-guest-key-{round}");
        let body = json!({
            "email": "racer@example.test",
            "idempotency_key": key,
            "lines": [{"product_id": product_id, "quantity": 2}]
        })
        .to_string();

        let (r1, r2) = tokio::join!(
            oneshot(&store, "POST", "/v1/store/checkout", None, Some(&body)),
            oneshot(&store, "POST", "/v1/store/checkout", None, Some(&body)),
        );

        let mut statuses = [r1.status, r2.status];
        statuses.sort_unstable();
        assert_eq!(
            statuses,
            [200, 201],
            "round {round} concurrent same-key statuses must be 200 and 201"
        );

        let b1: Value = serde_json::from_slice(&r1.body).expect("r1 json");
        let b2: Value = serde_json::from_slice(&r2.body).expect("r2 json");
        assert_eq!(b1["id"], b2["id"], "both callers receive the same order id");
        assert_eq!(b1, b2, "both callers receive identical shopper JSON");

        let count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM orders WHERE idempotency_key = $1")
            .bind(&key)
            .fetch_one(store.pool())
            .await
            .expect("count key")
            .get("n");
        assert_eq!(count, 1, "exactly one order row for key {key}");

        assert_eq!(
            stock_levels(&store, &cookie, wh_id, product_id).await.1,
            already_reserved + 2,
            "reserved stock increased exactly once"
        );
    }

    // Failed write whose key has no stored row still returns the original 409 error.
    let no_stock = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "racer@example.test",
                "idempotency_key": "concurrent-no-row-short",
                "lines": [{"product_id": product_id, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(no_stock.status, 409);
}

#[tokio::test]
async fn confirmation_read_requires_email() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Confirm Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-CONFIRM-1",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-CONFIRM-1").await;
    set_stock(&store, &cookie, wh_id, product_id, 10).await;

    let checkout = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "confirm-me@example.test",
                "idempotency_key": "confirm-guest-001",
                "lines": [{"product_id": product_id, "quantity": 2}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(checkout.status, 201);
    let checkout_body: Value = serde_json::from_slice(&checkout.body).expect("json");
    let guest_order_id = checkout_body["id"].as_str().expect("id");

    // Create a staff order to verify confirmation read hides staff orders as empty 404.
    let staff = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": wh_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "confirm-staff-001"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(staff.status, 201);
    let staff_body: Value = serde_json::from_slice(&staff.body).expect("staff json");
    let staff_order_id = staff_body["id"].as_str().expect("staff id");

    // Matching header (differently cased + spaces) returns 200 and identical shopper JSON.
    let ok = oneshot_with_guest_email(
        &store,
        "GET",
        &format!("/v1/store/orders/{guest_order_id}"),
        None,
        Some("  CONFIRM-ME@Example.TEST "),
        None,
    )
    .await;
    assert_eq!(ok.status, 200);
    let ok_body: Value = serde_json::from_slice(&ok.body).expect("ok json");
    assert_shopper_order_keys(&ok_body);
    assert_eq!(ok_body, checkout_body);

    // Staff cookie on matching GET does not change status or shopper JSON keys.
    let with_cookie = oneshot_with_guest_email(
        &store,
        "GET",
        &format!("/v1/store/orders/{guest_order_id}"),
        Some(&cookie),
        Some("confirm-me@example.test"),
        None,
    )
    .await;
    assert_eq!(with_cookie.status, 200);
    let cookie_body: Value = serde_json::from_slice(&with_cookie.body).expect("cookie json");
    assert_shopper_order_keys(&cookie_body);
    assert_eq!(cookie_body, checkout_body);

    // Missing header, wrong email, un-normalizable email, random id, and staff order id all return identical empty 404.
    let random_id = Uuid::now_v7();
    let fail_cases = [
        (
            "missing header",
            format!("/v1/store/orders/{guest_order_id}"),
            None,
        ),
        (
            "wrong email",
            format!("/v1/store/orders/{guest_order_id}"),
            Some("other@example.test"),
        ),
        (
            "invalid email",
            format!("/v1/store/orders/{guest_order_id}"),
            Some("not-an-email"),
        ),
        (
            "random order id",
            format!("/v1/store/orders/{random_id}"),
            Some("confirm-me@example.test"),
        ),
        (
            "staff order id",
            format!("/v1/store/orders/{staff_order_id}"),
            Some("confirm-me@example.test"),
        ),
    ];

    let mut fail_bodies: Vec<Vec<u8>> = Vec::new();
    for (label, uri, header) in fail_cases {
        let resp = oneshot_with_guest_email(&store, "GET", &uri, None, header, None).await;
        assert_eq!(resp.status, 404, "fail case {label} must return 404");
        assert!(
            resp.body.is_empty(),
            "fail case {label} must have empty body"
        );
        fail_bodies.push(resp.body);
    }
    for body in &fail_bodies[1..] {
        assert_eq!(body, &fail_bodies[0]);
    }
}

#[tokio::test]
async fn staff_reads_show_guest_email() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, ALL_PERMS).await;

    let vendor_id = create_vendor(&store, &cookie, "Fake Staff Read Vendor").await;
    let (product_id, _) = create_product(
        &store,
        &cookie,
        vendor_id,
        "SKU-STAFF-READ-1",
        "USD",
        1000,
        json!([]),
    )
    .await;
    let wh_id = create_warehouse(&store, &cookie, vendor_id, "WH-STAFF-READ-1").await;
    set_stock(&store, &cookie, wh_id, product_id, 10).await;

    // Place one guest order and one staff order.
    let guest_resp = oneshot(
        &store,
        "POST",
        "/v1/store/checkout",
        None,
        Some(
            &json!({
                "email": "Operator-Visible@Example.TEST",
                "idempotency_key": "staff-read-guest-001",
                "lines": [{"product_id": product_id, "quantity": 1}]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(guest_resp.status, 201);
    let guest_body: Value = serde_json::from_slice(&guest_resp.body).expect("guest json");
    let guest_id = guest_body["id"].as_str().expect("guest id");

    let staff_resp = oneshot(
        &store,
        "POST",
        "/v1/orders",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "warehouse_id": wh_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "staff-read-staff-001"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(staff_resp.status, 201);
    let staff_body: Value = serde_json::from_slice(&staff_resp.body).expect("staff json");
    let staff_id = staff_body["id"].as_str().expect("staff id");

    // Staff GET /v1/orders/{id} shows guest_email for guest order and null for staff order.
    let get_guest = oneshot(
        &store,
        "GET",
        &format!("/v1/orders/{guest_id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(get_guest.status, 200);
    let get_guest_body: Value = serde_json::from_slice(&get_guest.body).expect("json");
    assert_eq!(
        get_guest_body["guest_email"],
        "operator-visible@example.test"
    );

    let get_staff = oneshot(
        &store,
        "GET",
        &format!("/v1/orders/{staff_id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(get_staff.status, 200);
    let get_staff_body: Value = serde_json::from_slice(&get_staff.body).expect("json");
    assert!(get_staff_body["guest_email"].is_null());

    // Staff GET /v1/orders list includes guest_email on the guest row and null on the staff row.
    let list = oneshot(&store, "GET", "/v1/orders", Some(&cookie), None).await;
    assert_eq!(list.status, 200);
    let list_body: Value = serde_json::from_slice(&list.body).expect("list json");
    let orders = list_body["orders"].as_array().expect("orders array");
    let guest_row = orders
        .iter()
        .find(|o| o["id"] == guest_id)
        .expect("guest order in list");
    let staff_row = orders
        .iter()
        .find(|o| o["id"] == staff_id)
        .expect("staff order in list");
    assert_eq!(guest_row["guest_email"], "operator-visible@example.test");
    assert!(staff_row["guest_email"].is_null());

    // Shopper confirmation JSON still has exact shopper key set (email, no staff-only keys).
    let confirm = oneshot_with_guest_email(
        &store,
        "GET",
        &format!("/v1/store/orders/{guest_id}"),
        None,
        Some("operator-visible@example.test"),
        None,
    )
    .await;
    assert_eq!(confirm.status, 200);
    let confirm_body: Value = serde_json::from_slice(&confirm.body).expect("confirm json");
    assert_shopper_order_keys(&confirm_body);

    // Anonymous calls to staff order, draft, payment, fulfillment, and return routes still return 401.
    let closed_routes: Vec<(&str, String, Option<String>)> = vec![
        ("GET", "/v1/orders".to_owned(), None),
        ("GET", format!("/v1/orders/{guest_id}"), None),
        (
            "POST",
            "/v1/order-drafts".to_owned(),
            Some(json!({"vendor_id": vendor_id, "idempotency_key": "anon-d"}).to_string()),
        ),
        (
            "POST",
            format!("/v1/orders/{guest_id}/authorize"),
            Some(json!({"payment_ref": "p1", "idempotency_key": "anon-a"}).to_string()),
        ),
        (
            "POST",
            format!("/v1/orders/{guest_id}/capture"),
            Some(json!({"idempotency_key": "anon-c"}).to_string()),
        ),
        (
            "POST",
            format!("/v1/orders/{guest_id}/pay"),
            Some(json!({"payment_ref": "p2", "idempotency_key": "anon-p"}).to_string()),
        ),
        (
            "POST",
            format!("/v1/orders/{guest_id}/fulfill"),
            Some(json!({"fulfillment_ref": "f1", "idempotency_key": "anon-f"}).to_string()),
        ),
        (
            "POST",
            format!("/v1/orders/{guest_id}/fulfillments"),
            Some(
                json!({
                    "fulfillment_ref": "f2",
                    "line_ids": [],
                    "idempotency_key": "anon-fl"
                })
                .to_string(),
            ),
        ),
        (
            "POST",
            format!("/v1/orders/{guest_id}/returns"),
            Some(
                json!({
                    "line_id": Uuid::now_v7(),
                    "idempotency_key": "anon-r"
                })
                .to_string(),
            ),
        ),
    ];

    for (method, uri, body) in closed_routes {
        let resp = oneshot(&store, method, &uri, None, body.as_deref()).await;
        assert_eq!(resp.status, 401, "anonymous {method} {uri} must return 401");
    }
}
