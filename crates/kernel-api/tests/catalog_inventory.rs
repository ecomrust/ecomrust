//! Integration tests for catalog products, warehouses, and atomic durable stock reservations.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, oneshot_raw, session_cookie};
use serde_json::{Value, json};
use storage_postgres::PgStore;
use time::{Duration as TimeDuration, OffsetDateTime};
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
    let cookie = headquarters(
        &store,
        &["catalog.read", "catalog.write", "inventory.manage"],
    )
    .await;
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

/// Creates a product and warehouse, sets on-hand to `on_hand`, and returns their ids.
async fn stocked_product(
    store: &PgStore,
    cookie: &str,
    sku: &str,
    on_hand: i64,
) -> (String, String) {
    let vendor_id = Uuid::now_v7();
    let prod = oneshot(
        store,
        "POST",
        "/v1/products",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": sku,
                "title": "Stocked item",
                "currency": "USD",
                "price_minor": 1000
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(prod.status, 201);
    let product_id = serde_json::from_slice::<Value>(&prod.body).expect("json")["id"]
        .as_str()
        .expect("product id")
        .to_string();

    let wh = oneshot(
        store,
        "POST",
        "/v1/catalog/warehouses",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "code": format!("WH-{}", Uuid::now_v7().simple()),
                "name": "Race warehouse"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(wh.status, 201);
    let warehouse_id = serde_json::from_slice::<Value>(&wh.body).expect("json")["id"]
        .as_str()
        .expect("warehouse id")
        .to_string();

    let inv = oneshot(
        store,
        "PUT",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(cookie),
        Some(&json!({ "on_hand": on_hand }).to_string()),
    )
    .await;
    assert_eq!(inv.status, 200);
    (warehouse_id, product_id)
}

#[tokio::test]
async fn concurrent_reserves_for_the_last_unit_admit_exactly_one() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(
        &store,
        &["catalog.read", "catalog.write", "inventory.manage"],
    )
    .await;
    let (warehouse_id, product_id) = stocked_product(&store, &cookie, "SKU-LAST-UNIT", 1).await;

    let reserve = |key: &'static str| {
        let body = json!({
            "warehouse_id": warehouse_id,
            "product_id": product_id,
            "quantity": 1,
            "idempotency_key": key
        })
        .to_string();
        let store = &store;
        let cookie = cookie.as_str();
        async move { oneshot(store, "POST", "/v1/reservations", Some(cookie), Some(&body)).await }
    };

    let (first, second) = tokio::join!(reserve("race-a"), reserve("race-b"));
    let mut statuses = [first.status, second.status];
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [201, 409],
        "exactly one reservation may win the last unit"
    );

    let level = oneshot(
        &store,
        "GET",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(&cookie),
        None,
    )
    .await;
    let level: Value = serde_json::from_slice(&level.body).expect("json");
    assert_eq!(level["reserved"], 1);
    assert_eq!(level["available"], 0);
}

#[tokio::test]
async fn expired_reservations_return_stock_after_a_restart_sweep() {
    let (store, schema) = migrated_store().await;
    let cookie = headquarters(
        &store,
        &["catalog.read", "catalog.write", "inventory.manage"],
    )
    .await;
    let (warehouse_id, product_id) = stocked_product(&store, &cookie, "SKU-TTL", 2).await;

    let held = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 2,
                "idempotency_key": "ttl-hold",
                "ttl_seconds": 60
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(held.status, 201);
    let held_body: Value = serde_json::from_slice(&held.body).expect("json");
    let expires_at = held_body["expires_at_unix"].as_i64().expect("expiry");
    let now = OffsetDateTime::now_utc().unix_timestamp();
    assert!((now + 50..=now + 70).contains(&expires_at), "ttl honored");

    let blocked = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 1,
                "idempotency_key": "ttl-blocked"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        blocked.status, 409,
        "held stock is unavailable before expiry"
    );

    // Reopen the store as a restarted process would, then sweep past the deadline.
    drop(store);
    let url = common::require_database_url();
    let reopened = PgStore::connect_with_schema(&url, schema.name())
        .await
        .expect("reopen store");
    let later = OffsetDateTime::now_utc() + TimeDuration::seconds(120);
    let expired = kernel_api::sweep_expired_reservations(&reopened, later)
        .await
        .expect("sweep");
    assert_eq!(expired, 1);

    let level = oneshot(
        &reopened,
        "GET",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(&cookie),
        None,
    )
    .await;
    let level: Value = serde_json::from_slice(&level.body).expect("json");
    assert_eq!(level["reserved"], 0);
    assert_eq!(level["available"], 2);

    let again = oneshot(
        &reopened,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 2,
                "idempotency_key": "ttl-after"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        again.status, 201,
        "stock is reservable again after the sweep"
    );
}

#[tokio::test]
async fn product_with_size_and_color_variants_can_be_created_and_read_through_api() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write"]).await;
    let vendor_id = Uuid::now_v7();

    let created = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": "KURTA-IND-001",
                "title": "Handloom Kurta",
                "currency": "inr",
                "price_minor": 149_900,
                "variants": [
                    { "sku": "KURTA-IND-001-M-INDIGO", "size": "M", "color": "Indigo" },
                    { "sku": "KURTA-IND-001-L-BLACK", "size": "L", "color": "Black", "price_minor": 159_900 }
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201);
    let body: Value = serde_json::from_slice(&created.body).expect("json");
    assert_eq!(body["currency"], "INR");
    assert_eq!(body["price_minor"], 149_900);
    let product_id = body["id"].as_str().expect("product id");
    let created_variants = body["variants"].as_array().expect("variants array");
    assert_eq!(created_variants.len(), 2);

    // Read single product with variants
    let fetched = oneshot(
        &store,
        "GET",
        &format!("/v1/products/{product_id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(fetched.status, 200);
    let fetched_body: Value = serde_json::from_slice(&fetched.body).expect("json");
    let fetched_variants = fetched_body["variants"].as_array().expect("variants");
    assert_eq!(fetched_variants.len(), 2);
    assert!(
        fetched_variants
            .iter()
            .any(|v| v["size"] == "M" && v["color"] == "Indigo")
    );
    assert!(
        fetched_variants
            .iter()
            .any(|v| v["size"] == "L" && v["color"] == "Black" && v["price_minor"] == 159_900)
    );

    // Read dedicated variants endpoint
    let variants_resp = oneshot(
        &store,
        "GET",
        &format!("/v1/products/{product_id}/variants"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(variants_resp.status, 200);
    let variants_list: Vec<Value> = serde_json::from_slice(&variants_resp.body).expect("json");
    assert_eq!(variants_list.len(), 2);

    // List products includes nested variants
    let listed = oneshot(&store, "GET", "/v1/products", Some(&cookie), None).await;
    assert_eq!(listed.status, 200);
    let list_body: Vec<Value> = serde_json::from_slice(&listed.body).expect("json");
    let found = list_body
        .iter()
        .find(|p| p["id"] == product_id)
        .expect("product in list");
    assert_eq!(found["variants"].as_array().expect("variants").len(), 2);
}

#[tokio::test]
async fn invalid_currency_duplicate_variants_and_unknown_fields_are_rejected() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write"]).await;
    let vendor_id = Uuid::now_v7();

    // Non-alpha currency rejected with 400
    let bad_currency = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": "SKU-BAD-CURR",
                "title": "Bad Currency",
                "currency": "123",
                "price_minor": 500
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(bad_currency.status, 400);

    // Duplicate (size, color) variant rejected with 400
    let dup_variant = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": "SKU-DUP-VAR",
                "title": "Dup Variant",
                "currency": "INR",
                "price_minor": 500,
                "variants": [
                    { "sku": "SKU-DUP-1", "size": "M", "color": "Red" },
                    { "sku": "SKU-DUP-2", "size": "m", "color": "red" }
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(dup_variant.status, 400);

    // Unknown field rejected by serde(deny_unknown_fields) with 422
    let unknown_field = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": "SKU-UNK",
                "title": "Unknown Field",
                "currency": "INR",
                "price_minor": 500,
                "unexpected": true
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(unknown_field.status, 422);
}

#[tokio::test]
async fn setting_on_hand_below_reserved_returns_conflict() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(
        &store,
        &["catalog.read", "catalog.write", "inventory.manage"],
    )
    .await;
    let (warehouse_id, product_id) = stocked_product(&store, &cookie, "SKU-CONFLICT", 5).await;

    let res = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&cookie),
        Some(
            &json!({
                "warehouse_id": warehouse_id,
                "product_id": product_id,
                "quantity": 4,
                "idempotency_key": "idem-conflict-hold"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res.status, 201);

    // Attempting to lower on_hand below reserved (4) violates CHECK constraint -> 409 Conflict
    let bad_set = oneshot(
        &store,
        "PUT",
        &format!("/v1/inventory/{warehouse_id}/{product_id}"),
        Some(&cookie),
        Some(&json!({ "on_hand": 2 }).to_string()),
    )
    .await;
    assert_eq!(bad_set.status, 409);
}

#[tokio::test]
async fn warehouse_scoped_staff_can_release_own_warehouse_reservation_and_is_denied_other() {
    let (store, _schema) = migrated_store().await;
    let hq_cookie = headquarters(
        &store,
        &["catalog.read", "catalog.write", "inventory.manage"],
    )
    .await;
    let vendor_id = kernel::open_vendor(&store, "Scoped Vendor")
        .await
        .expect("open vendor");

    let create_wh = |code: &'static str, name: &'static str| {
        let store = &store;
        let hq_cookie = &hq_cookie;
        async move {
            let resp = oneshot(
                store,
                "POST",
                "/v1/catalog/warehouses",
                Some(hq_cookie),
                Some(
                    &json!({
                        "vendor_id": vendor_id,
                        "code": code,
                        "name": name
                    })
                    .to_string(),
                ),
            )
            .await;
            assert_eq!(resp.status, 201);
            serde_json::from_slice::<Value>(&resp.body).expect("json")["id"]
                .as_str()
                .expect("wh id")
                .to_string()
        }
    };
    let wh_a = create_wh("WH-SCOPE-A", "Warehouse A").await;
    let wh_b = create_wh("WH-SCOPE-B", "Warehouse B").await;
    let wh_a_id: Uuid = wh_a.parse().expect("uuid");

    let prod_resp = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&hq_cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": "SKU-WH-SCOPE",
                "title": "Scoped Stock Item",
                "currency": "INR",
                "price_minor": 10_000
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(prod_resp.status, 201);
    let prod_id = serde_json::from_slice::<Value>(&prod_resp.body).expect("json")["id"]
        .as_str()
        .expect("prod id")
        .to_string();

    for wh in [&wh_a, &wh_b] {
        let put = oneshot(
            &store,
            "PUT",
            &format!("/v1/inventory/{wh}/{prod_id}"),
            Some(&hq_cookie),
            Some(&json!({ "on_hand": 5 }).to_string()),
        )
        .await;
        assert_eq!(put.status, 200);
    }

    // Reserve in both warehouses
    let res_a = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&hq_cookie),
        Some(
            &json!({
                "warehouse_id": wh_a,
                "product_id": prod_id,
                "quantity": 2,
                "idempotency_key": "idem-wh-a"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res_a.status, 201);
    let res_a_id = serde_json::from_slice::<Value>(&res_a.body).expect("json")["id"]
        .as_str()
        .expect("id")
        .to_string();

    let res_b = oneshot(
        &store,
        "POST",
        "/v1/reservations",
        Some(&hq_cookie),
        Some(
            &json!({
                "warehouse_id": wh_b,
                "product_id": prod_id,
                "quantity": 2,
                "idempotency_key": "idem-wh-b"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(res_b.status, 201);
    let res_b_id = serde_json::from_slice::<Value>(&res_b.body).expect("json")["id"]
        .as_str()
        .expect("id")
        .to_string();

    // Create warehouse-scoped staff bound only to wh_a with inventory.manage
    let staff_email = format!("wh-a-op-{}@example.test", Uuid::now_v7().simple());
    kernel::hire_staff(
        &store,
        &staff_email,
        PASSWORD,
        kernel::StaffPlacement::Warehouse(wh_a_id),
        &["inventory.manage".to_string()],
    )
    .await
    .expect("hire warehouse staff");

    let login = oneshot(
        &store,
        "POST",
        "/v1/session",
        None,
        Some(&json!({"email": staff_email, "password": PASSWORD}).to_string()),
    )
    .await;
    assert_eq!(login.status, 204);
    let wh_cookie = session_cookie(login.set_cookie.as_deref().expect("cookie"));

    // Denied on wh_b
    let denied = oneshot(
        &store,
        "POST",
        &format!("/v1/reservations/{res_b_id}/release"),
        Some(&wh_cookie),
        None,
    )
    .await;
    assert_eq!(denied.status, 403);

    // Allowed on wh_a
    let allowed = oneshot(
        &store,
        "POST",
        &format!("/v1/reservations/{res_a_id}/release"),
        Some(&wh_cookie),
        None,
    )
    .await;
    assert_eq!(allowed.status, 200);
}

/// Temp directory for one test's media bytes. Obviously fake, unique per test.
fn media_dir_for_test() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("ecomrust-media-test-{}", Uuid::now_v7().simple()))
}

/// Creates a vendor through HQ and returns its id, so staff can be scoped to it.
async fn create_vendor(store: &PgStore, hq_cookie: &str, name: &str) -> Uuid {
    let created: Value = serde_json::from_slice(
        &oneshot(
            store,
            "POST",
            "/v1/vendors",
            Some(hq_cookie),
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

/// Creates a vendor-scoped staff member through HQ and returns a session cookie.
async fn vendor_staff(
    store: &PgStore,
    hq_cookie: &str,
    vendor_id: Uuid,
    permissions: &[&str],
) -> String {
    let address = format!("vendor-media-{}@example.test", Uuid::now_v7().simple());
    let created = oneshot(
        store,
        "POST",
        &format!("/v1/vendors/{vendor_id}/employees"),
        Some(hq_cookie),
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

/// Creates a fake product for `vendor_id` and returns its id text.
async fn fake_media_product(store: &PgStore, cookie: &str, vendor_id: Uuid, sku: &str) -> String {
    let created = oneshot(
        store,
        "POST",
        "/v1/products",
        Some(cookie),
        Some(
            &json!({
                "vendor_id": vendor_id,
                "sku": sku,
                "title": "Fake media product",
                "currency": "USD",
                "price_minor": 500
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201);
    let body: Value = serde_json::from_slice(&created.body).expect("json");
    body["id"].as_str().expect("product id").to_owned()
}

/// Obviously fake media bytes. Never a real asset.
const FAKE_MEDIA: &[u8] = b"\x89PNG-fake-media-bytes";

#[tokio::test]
async fn media_attach_stores_bytes_and_metadata_without_touching_price_or_audit_gaps() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write", "audit.read"]).await;
    let vendor_id = Uuid::now_v7();
    let product_id = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-001").await;
    let dir = media_dir_for_test();

    let attached = oneshot_raw(
        &store,
        Some(&dir),
        "POST",
        &format!("/v1/products/{product_id}/media"),
        Some(&cookie),
        Some("image/png"),
        FAKE_MEDIA.to_vec(),
    )
    .await;
    assert_eq!(attached.status, 201, "attach must succeed");
    let media: Value = serde_json::from_slice(&attached.body).expect("json");
    assert_eq!(media["content_type"], "image/png");
    assert_eq!(media["byte_size"], FAKE_MEDIA.len() as i64);
    assert_eq!(
        media["checksum"],
        plugin_host::sha256_hex(FAKE_MEDIA).as_str()
    );
    let storage_key = media["storage_key"].as_str().expect("storage_key");
    let on_disk = std::fs::read(dir.join(storage_key)).expect("bytes written");
    assert_eq!(on_disk, FAKE_MEDIA, "stored bytes must match the upload");

    // Price is unchanged by the attach.
    let product: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/products/{product_id}"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    assert_eq!(product["price_minor"], 500);

    // The attach writes an audit record naming the product subject.
    let audit: Value = serde_json::from_slice(
        &oneshot(&store, "GET", "/v1/audit", Some(&cookie), None)
            .await
            .body,
    )
    .expect("json");
    let subject = format!("product:{product_id}");
    let found = audit["events"]
        .as_array()
        .expect("audit events")
        .iter()
        .any(|row| row["action"] == "product.media_attached" && row["subject"] == subject.as_str());
    assert!(
        found,
        "attach must append a product.media_attached audit record"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_list_metadata_and_cross_product_lookup_keep_duplicate_checksums_separate() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write"]).await;
    let vendor_id = Uuid::now_v7();
    let product_a = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-LIST-A").await;
    let product_b = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-LIST-B").await;
    let dir = media_dir_for_test();

    let empty: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/products/{product_a}/media"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    assert_eq!(empty, json!([]), "a product with no media lists nothing");

    let mut ids = Vec::new();
    for _ in 0..2 {
        let attached = oneshot_raw(
            &store,
            Some(&dir),
            "POST",
            &format!("/v1/products/{product_a}/media"),
            Some(&cookie),
            Some("image/png"),
            FAKE_MEDIA.to_vec(),
        )
        .await;
        assert_eq!(attached.status, 201);
        let body: Value = serde_json::from_slice(&attached.body).expect("json");
        ids.push(body["id"].as_str().expect("media id").to_owned());
    }
    assert_ne!(ids[0], ids[1], "same bytes create two metadata rows");

    let listed: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/products/{product_a}/media"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    let rows = listed.as_array().expect("list");
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r["checksum"] == plugin_host::sha256_hex(FAKE_MEDIA).as_str())
    );

    let one = oneshot(
        &store,
        "GET",
        &format!("/v1/products/{product_a}/media/{}", ids[0]),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(one.status, 200);

    let other_product = oneshot(
        &store,
        "GET",
        &format!("/v1/products/{product_b}/media/{}", ids[0]),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        other_product.status, 404,
        "a media id must belong to the product in the path"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_content_returns_stored_bytes_and_missing_file_fails_closed() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write"]).await;
    let vendor_id = Uuid::now_v7();
    let product_id = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-CONTENT").await;
    let dir = media_dir_for_test();

    let attached = oneshot_raw(
        &store,
        Some(&dir),
        "POST",
        &format!("/v1/products/{product_id}/media"),
        Some(&cookie),
        Some("image/png"),
        FAKE_MEDIA.to_vec(),
    )
    .await;
    let media: Value = serde_json::from_slice(&attached.body).expect("json");
    let media_id = media["id"].as_str().expect("media id");
    let storage_key = media["storage_key"].as_str().expect("storage_key");

    let content = oneshot_raw(
        &store,
        Some(&dir),
        "GET",
        &format!("/v1/products/{product_id}/media/{media_id}/content"),
        Some(&cookie),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(content.status, 200);
    assert_eq!(
        content.body, FAKE_MEDIA,
        "content must return the stored bytes"
    );

    std::fs::remove_file(dir.join(storage_key)).expect("remove stored file");
    let missing = oneshot_raw(
        &store,
        Some(&dir),
        "GET",
        &format!("/v1/products/{product_id}/media/{media_id}/content"),
        Some(&cookie),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(missing.status, 404, "a missing file must fail closed");
    assert_ne!(
        missing.body, FAKE_MEDIA,
        "a missing file must not invent bytes"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_attach_fails_closed_without_media_dir_and_leaves_no_row() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write"]).await;
    let vendor_id = Uuid::now_v7();
    let product_id = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-NODIR").await;

    let attached = oneshot_raw(
        &store,
        None,
        "POST",
        &format!("/v1/products/{product_id}/media"),
        Some(&cookie),
        Some("image/png"),
        FAKE_MEDIA.to_vec(),
    )
    .await;
    assert_eq!(
        attached.status, 503,
        "unset ECOMRUST_MEDIA_DIR must reject the attach"
    );

    let listed: Value = serde_json::from_slice(
        &oneshot(
            &store,
            "GET",
            &format!("/v1/products/{product_id}/media"),
            Some(&cookie),
            None,
        )
        .await
        .body,
    )
    .expect("json");
    assert_eq!(
        listed,
        json!([]),
        "a rejected attach must not leave a metadata row"
    );
}

#[tokio::test]
async fn media_metadata_only_attach_checks_stored_bytes_and_rejects_escape_keys() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write"]).await;
    let vendor_id = Uuid::now_v7();
    let product_id = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-META").await;
    let dir = media_dir_for_test();
    std::fs::create_dir_all(dir.join("manual")).expect("create manual dir");
    std::fs::write(dir.join("manual/ok.bin"), FAKE_MEDIA).expect("write stored bytes");
    let uri = format!("/v1/products/{product_id}/media");
    let metadata = |key: &str, checksum: &str, size: i64| {
        json!({
            "content_type": "image/png",
            "storage_key": key,
            "checksum": checksum,
            "byte_size": size
        })
        .to_string()
    };
    let good_checksum = plugin_host::sha256_hex(FAKE_MEDIA);

    let ok = oneshot_raw(
        &store,
        Some(&dir),
        "POST",
        &uri,
        Some(&cookie),
        Some("application/json"),
        metadata("manual/ok.bin", &good_checksum, FAKE_MEDIA.len() as i64).into_bytes(),
    )
    .await;
    assert_eq!(
        ok.status, 201,
        "matching stored bytes are recorded as metadata"
    );

    let wrong_checksum = oneshot_raw(
        &store,
        Some(&dir),
        "POST",
        &uri,
        Some(&cookie),
        Some("application/json"),
        metadata("manual/ok.bin", &"0".repeat(64), FAKE_MEDIA.len() as i64).into_bytes(),
    )
    .await;
    assert_eq!(
        wrong_checksum.status, 422,
        "a checksum that does not match fails closed"
    );

    for escape in [
        "../escape.bin",
        "/etc/passwd",
        "",
        "manual/../../escape.bin",
    ] {
        let rejected = oneshot_raw(
            &store,
            Some(&dir),
            "POST",
            &uri,
            Some(&cookie),
            Some("application/json"),
            metadata(escape, &good_checksum, FAKE_MEDIA.len() as i64).into_bytes(),
        )
        .await;
        assert_eq!(
            rejected.status, 400,
            "storage key {escape:?} must be rejected"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_attach_rejects_oversize_bodies_and_other_vendor_staff() {
    let (store, _schema) = migrated_store().await;
    let hq = headquarters(
        &store,
        &[
            "catalog.read",
            "catalog.write",
            "vendor_employee.create",
            "vendor.create",
        ],
    )
    .await;
    let vendor_a = create_vendor(&store, &hq, "Vendor A").await;
    let vendor_b = create_vendor(&store, &hq, "Vendor B").await;
    let product_a = fake_media_product(&store, &hq, vendor_a, "SKU-MEDIA-RBAC").await;
    let dir = media_dir_for_test();

    let oversize = vec![0_u8; 2 * 1024 * 1024 + 1];
    let too_big = oneshot_raw(
        &store,
        Some(&dir),
        "POST",
        &format!("/v1/products/{product_a}/media"),
        Some(&hq),
        Some("image/png"),
        oversize,
    )
    .await;
    assert_eq!(
        too_big.status, 413,
        "bodies over the 2 MiB limit are rejected"
    );

    let staff_b = vendor_staff(&store, &hq, vendor_b, &["catalog.read", "catalog.write"]).await;
    let attach_denied = oneshot_raw(
        &store,
        Some(&dir),
        "POST",
        &format!("/v1/products/{product_a}/media"),
        Some(&staff_b),
        Some("image/png"),
        FAKE_MEDIA.to_vec(),
    )
    .await;
    assert_eq!(
        attach_denied.status, 403,
        "another vendor cannot attach media"
    );

    let list_denied = oneshot(
        &store,
        "GET",
        &format!("/v1/products/{product_a}/media"),
        Some(&staff_b),
        None,
    )
    .await;
    assert_eq!(list_denied.status, 403, "another vendor cannot list media");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_media_attaches_get_distinct_keys_and_rows() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["catalog.read", "catalog.write"]).await;
    let vendor_id = Uuid::now_v7();
    let product_id = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-CONC").await;
    let dir = media_dir_for_test();
    let uri = format!("/v1/products/{product_id}/media");

    let attach = || {
        oneshot_raw(
            &store,
            Some(&dir),
            "POST",
            &uri,
            Some(&cookie),
            Some("image/png"),
            FAKE_MEDIA.to_vec(),
        )
    };
    let (a, b, c, d) = tokio::join!(attach(), attach(), attach(), attach());
    let mut keys = Vec::new();
    for call in [a, b, c, d] {
        assert_eq!(call.status, 201);
        let body: Value = serde_json::from_slice(&call.body).expect("json");
        keys.push(body["storage_key"].as_str().expect("key").to_owned());
    }
    keys.sort();
    keys.dedup();
    assert_eq!(
        keys.len(),
        4,
        "each concurrent attach gets its own storage key"
    );

    let listed: Value =
        serde_json::from_slice(&oneshot(&store, "GET", &uri, Some(&cookie), None).await.body)
            .expect("json");
    assert_eq!(listed.as_array().expect("list").len(), 4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_attach_with_idempotency_key_returns_existing_row_on_repeat() {
    let (store, _schema) = migrated_store().await;
    let media_dir = media_dir_for_test();
    let cookie = headquarters(&store, &["vendor.create", "catalog.read", "catalog.write"]).await;
    let vendor_id = create_vendor(&store, &cookie, "Media Idem Vendor").await;
    let product_id = fake_media_product(&store, &cookie, vendor_id, "SKU-MEDIA-IDEM").await;

    let body = json!({
        "content_type": "image/png",
        "content_base64": "ZmFrZS1tZWRpYS1ieXRlcw==",
        "idempotency_key": "media-idem-1",
    })
    .to_string()
    .into_bytes();

    let first = oneshot_raw(
        &store,
        Some(media_dir.as_path()),
        "POST",
        &format!("/v1/products/{product_id}/media"),
        Some(&cookie),
        Some("application/json"),
        body.clone(),
    )
    .await;
    assert_eq!(first.status, 201);
    let first_json: Value = serde_json::from_slice(&first.body).expect("json");

    let second = oneshot_raw(
        &store,
        Some(media_dir.as_path()),
        "POST",
        &format!("/v1/products/{product_id}/media"),
        Some(&cookie),
        Some("application/json"),
        body,
    )
    .await;
    assert_eq!(
        second.status, 200,
        "repeat attach with same idempotency_key returns 200"
    );
    let second_json: Value = serde_json::from_slice(&second.body).expect("json");
    assert_eq!(first_json["id"], second_json["id"]);

    let listed = oneshot_raw(
        &store,
        Some(media_dir.as_path()),
        "GET",
        &format!("/v1/products/{product_id}/media"),
        Some(&cookie),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(listed.status, 200);
    let list_json: Value = serde_json::from_slice(&listed.body).expect("json");
    assert_eq!(list_json.as_array().expect("media list").len(), 1);
}
