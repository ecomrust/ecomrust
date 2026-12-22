//! Public catalog list tests against real Postgres.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

async fn headquarters(store: &storage_postgres::PgStore, permissions: &[&str]) -> String {
    let address = format!("hq-store-{}@example.test", Uuid::now_v7().simple());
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

fn assert_public_product_fields(product: &Value) {
    let object = product.as_object().expect("product object");
    for key in [
        "id",
        "vendor_id",
        "title",
        "currency",
        "price_minor",
        "variants",
    ] {
        assert!(object.contains_key(key), "public product has {key}");
    }
    assert!(!object.contains_key("sku"), "public product omits sku");
    assert!(
        !object.contains_key("active"),
        "public product omits active"
    );
    let variants = product["variants"].as_array().expect("variants array");
    for variant in variants {
        let variant_object = variant.as_object().expect("variant object");
        for key in ["id", "size", "color", "price_minor"] {
            assert!(variant_object.contains_key(key), "public variant has {key}");
        }
        assert!(
            !variant_object.contains_key("sku"),
            "public variant omits sku"
        );
        assert!(
            !variant_object.contains_key("active"),
            "public variant omits active"
        );
        assert!(
            variant["price_minor"].is_number(),
            "public variant price_minor is a number"
        );
    }
}

#[tokio::test]
async fn list_active() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.read", "catalog.write"]).await;

    let vendor_a = create_vendor(&store, &cookie, "Fake North Stall").await;
    let vendor_b = create_vendor(&store, &cookie, "Fake South Stall").await;

    let product_a = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_a,
                "sku": "SKU-FAKE-NORTH-001",
                "title": "Fake North Shirt",
                "currency": "USD",
                "price_minor": 2500,
                "variants": [
                    {
                        "sku": "SKU-FAKE-NORTH-001-M-BLUE",
                        "size": "M",
                        "color": "Blue"
                    }
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(product_a.status, 201);
    let product_a_body: Value = serde_json::from_slice(&product_a.body).expect("product a");
    let product_a_id = product_a_body["id"].as_str().expect("product a id");

    let product_b = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor_b,
                "sku": "SKU-FAKE-SOUTH-001",
                "title": "Fake South Hat",
                "currency": "USD",
                "price_minor": 1800,
                "variants": [
                    {
                        "sku": "SKU-FAKE-SOUTH-001-S-RED",
                        "size": "S",
                        "color": "Red",
                        "price_minor": 1900
                    }
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(product_b.status, 201);
    let product_b_body: Value = serde_json::from_slice(&product_b.body).expect("product b");
    let product_b_id = product_b_body["id"].as_str().expect("product b id");

    let inactive_id = Uuid::now_v7();
    let mut tx = storage_contract::StoragePort::begin(&store)
        .await
        .expect("begin");
    <storage_postgres::PgTx as storage_contract::CatalogInventoryPort>::create_product(
        &mut tx,
        &storage_contract::ProductRow {
            id: inactive_id,
            vendor_id: vendor_a,
            sku: "SKU-FAKE-HIDDEN-001".to_owned(),
            title: "Fake Hidden Coat".to_owned(),
            currency: "USD".to_owned(),
            price_minor: 9900,
            active: false,
        },
    )
    .await
    .expect("create inactive product");
    storage_contract::StorageTx::commit(tx)
        .await
        .expect("commit inactive product");

    let listed = oneshot(&store, "GET", "/v1/store/products", None, None).await;
    assert_eq!(listed.status, 200);
    let rows: Value = serde_json::from_slice(&listed.body).expect("public list json");
    let products = rows.as_array().expect("public product array");
    let ids: Vec<&str> = products
        .iter()
        .map(|row| row["id"].as_str().expect("listed id"))
        .collect();
    assert!(
        ids.contains(&product_a_id),
        "active product from first vendor"
    );
    assert!(
        ids.contains(&product_b_id),
        "active product from second vendor"
    );
    assert!(
        !ids.contains(&inactive_id.to_string().as_str()),
        "inactive product stays off the public list"
    );

    for product in products {
        assert_public_product_fields(product);
    }

    let north = products
        .iter()
        .find(|row| row["id"] == product_a_id)
        .expect("north product");
    let north_variant = &north["variants"][0];
    assert_eq!(
        north_variant["price_minor"], 2500,
        "a variant with no price uses the product price"
    );

    let with_cookie = oneshot(&store, "GET", "/v1/store/products", Some(&cookie), None).await;
    assert_eq!(with_cookie.status, 200);
    let cookie_rows: Value = serde_json::from_slice(&with_cookie.body).expect("cookie list json");
    let cookie_products = cookie_rows.as_array().expect("cookie product array");
    for product in cookie_products {
        assert_public_product_fields(product);
    }

    let staff = oneshot(&store, "GET", "/v1/products", None, None).await;
    assert_eq!(staff.status, 401);
}
