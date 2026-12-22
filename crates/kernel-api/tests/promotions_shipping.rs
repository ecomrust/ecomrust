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
    "vendor_employee.create",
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

async fn vendor_staff_cookie(
    store: &storage_postgres::PgStore,
    hq: &str,
    vendor_id: Uuid,
    permissions: &[&str],
) -> String {
    let address = format!("vs-promo-{}@example.test", Uuid::now_v7().simple());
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

async fn create_promotion(
    store: &storage_postgres::PgStore,
    cookie: &str,
    vendor_id: Uuid,
    code: &str,
    kind: &str,
    value: i64,
    active: bool,
) -> common::Call {
    oneshot(
        store,
        "POST",
        "/v1/promotions",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "code": code,
                "kind": kind,
                "value": value,
                "active": active,
            })
            .to_string(),
        ),
    )
    .await
}

async fn apply_code(
    store: &storage_postgres::PgStore,
    cookie: &str,
    order_id: &str,
    code: &str,
) -> common::Call {
    oneshot(
        store,
        "POST",
        &format!("/v1/orders/{order_id}/promotion"),
        Some(cookie),
        Some(&json!({ "code": code }).to_string()),
    )
    .await
}

#[tokio::test]
async fn percent_promotion_floors_and_caps_at_the_subtotal() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Percent Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-PROMO-PCT", 3000).await;
    let order = create_pending(
        &store,
        &cookie,
        vendor,
        &product_id,
        &warehouse_id,
        "promo-pct-1",
    )
    .await;
    let order_id = order["id"].as_str().expect("order id").to_owned();

    let created = create_promotion(&store, &cookie, vendor, "TEN", "percent_bps", 1000, true).await;
    assert_eq!(created.status, 201);
    let applied = apply_code(&store, &cookie, &order_id, "TEN").await;
    assert_eq!(applied.status, 200);
    let updated: Value = serde_json::from_slice(&applied.body).expect("json");
    assert_eq!(updated["discount_minor"], 300);
    assert_eq!(updated["tax_minor"], 300);
    assert_eq!(updated["total_minor"], 3000);

    let full = create_promotion(&store, &cookie, vendor, "ALL", "percent_bps", 10000, true).await;
    assert_eq!(full.status, 201);
    let capped = apply_code(&store, &cookie, &order_id, "ALL").await;
    assert_eq!(capped.status, 200);
    let capped_order: Value = serde_json::from_slice(&capped.body).expect("json");
    assert_eq!(capped_order["discount_minor"], 3000);
    assert_eq!(capped_order["tax_minor"], 300);
    assert_eq!(capped_order["total_minor"], 300);
}

#[tokio::test]
async fn promotion_replace_rejection_rbac_and_audit() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, PERMISSIONS).await;
    let vendor = create_vendor(&store, &cookie, "Replace Vendor").await;
    let other = create_vendor(&store, &cookie, "Other Vendor").await;
    let (product_id, warehouse_id) =
        seed_catalog(&store, &cookie, vendor, "SKU-PROMO-REP", 2000).await;
    let order = create_pending(
        &store,
        &cookie,
        vendor,
        &product_id,
        &warehouse_id,
        "promo-rep-1",
    )
    .await;
    let order_id = order["id"].as_str().expect("order id").to_owned();

    assert_eq!(
        create_promotion(&store, &cookie, vendor, "SAVE500", "fixed", 500, true)
            .await
            .status,
        201
    );
    assert_eq!(
        create_promotion(&store, &cookie, vendor, "SAVE200", "fixed", 200, true)
            .await
            .status,
        201
    );
    assert_eq!(
        create_promotion(&store, &cookie, vendor, "OFF", "fixed", 100, false)
            .await
            .status,
        201
    );
    assert_eq!(
        create_promotion(&store, &cookie, other, "OTHER", "fixed", 100, true)
            .await
            .status,
        201
    );

    let first = apply_code(&store, &cookie, &order_id, "SAVE500").await;
    assert_eq!(first.status, 200);
    let first_order: Value = serde_json::from_slice(&first.body).expect("json");
    let replaced = apply_code(&store, &cookie, &order_id, "SAVE200").await;
    assert_eq!(replaced.status, 200);
    let replaced_order: Value = serde_json::from_slice(&replaced.body).expect("json");
    assert_ne!(replaced_order["promotion_id"], first_order["promotion_id"]);
    assert_eq!(replaced_order["discount_minor"], 200);
    assert_eq!(replaced_order["total_minor"], 2000);

    for code in ["MISSING", "OFF", "OTHER"] {
        let rejected = apply_code(&store, &cookie, &order_id, code).await;
        assert_eq!(rejected.status, 422, "{code} must be rejected");
    }
    let unchanged: Value = serde_json::from_slice(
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
    assert_eq!(unchanged["discount_minor"], 200);
    assert_eq!(unchanged["total_minor"], 2000);

    let pay = oneshot(
        &store,
        "POST",
        &format!("/v1/orders/{order_id}/pay"),
        Some(&cookie),
        Some(&json!({ "payment_ref": "MANUAL-PAY-PROMO" }).to_string()),
    )
    .await;
    assert_eq!(pay.status, 200);
    let paid_apply = apply_code(&store, &cookie, &order_id, "SAVE500").await;
    assert_eq!(paid_apply.status, 409);
    let paid: Value = serde_json::from_slice(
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
    assert_eq!(paid["total_minor"], 2000);

    let reader =
        vendor_staff_cookie(&store, &cookie, vendor, &["order.write", "catalog.read"]).await;
    let denied_create = create_promotion(&store, &reader, vendor, "NOPE", "fixed", 50, true).await;
    assert_eq!(denied_create.status, 403);

    let outsider =
        vendor_staff_cookie(&store, &cookie, other, &["order.write", "catalog.write"]).await;
    let pending = create_pending(
        &store,
        &cookie,
        vendor,
        &product_id,
        &warehouse_id,
        "promo-rep-2",
    )
    .await;
    let pending_id = pending["id"].as_str().expect("order id");
    let denied_apply = apply_code(&store, &outsider, pending_id, "SAVE500").await;
    assert_eq!(denied_apply.status, 403);

    let draft = oneshot(
        &store,
        "POST",
        "/v1/order-drafts",
        Some(&cookie),
        Some(&json!({"vendor_id": vendor, "idempotency_key": "promo-empty"}).to_string()),
    )
    .await;
    assert_eq!(draft.status, 201);
    let draft_body: Value = serde_json::from_slice(&draft.body).expect("json");
    let draft_id = draft_body["id"].as_str().expect("draft id").to_owned();
    let empty_apply = apply_code(&store, &cookie, &draft_id, "SAVE500").await;
    assert_eq!(empty_apply.status, 200);
    let empty: Value = serde_json::from_slice(&empty_apply.body).expect("json");
    assert_eq!(empty["discount_minor"], 0);

    let lined = oneshot(
        &store,
        "PUT",
        &format!("/v1/order-drafts/{draft_id}"),
        Some(&cookie),
        Some(
            &json!({
                "lines": [{
                    "product_id": product_id,
                    "warehouse_id": warehouse_id,
                    "quantity": 1
                }]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(lined.status, 200);
    let draft_apply = apply_code(&store, &cookie, &draft_id, "SAVE500").await;
    assert_eq!(draft_apply.status, 200);
    let draft_applied: Value = serde_json::from_slice(&draft_apply.body).expect("json");
    assert_eq!(draft_applied["discount_minor"], 500);

    let audit: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/audit?limit=200", Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    let actions: Vec<&str> = audit["events"]
        .as_array()
        .expect("audit")
        .iter()
        .filter_map(|event| event["action"].as_str())
        .collect();
    assert!(actions.contains(&"promotion.applied"));

    let outbox: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/outbox", Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    let topics: Vec<&str> = outbox["events"]
        .as_array()
        .expect("outbox")
        .iter()
        .filter_map(|event| event["topic"].as_str())
        .collect();
    assert!(topics.iter().all(|topic| !topic.contains("promotion")));
}
