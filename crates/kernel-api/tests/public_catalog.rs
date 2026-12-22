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

async fn insert_product(
    store: &storage_postgres::PgStore,
    id: Uuid,
    vendor_id: Uuid,
    sku: &str,
    title: &str,
    active: bool,
) {
    let mut tx = storage_contract::StoragePort::begin(store)
        .await
        .expect("begin");
    <storage_postgres::PgTx as storage_contract::CatalogInventoryPort>::create_product(
        &mut tx,
        &storage_contract::ProductRow {
            id,
            vendor_id,
            sku: sku.to_owned(),
            title: title.to_owned(),
            currency: "USD".to_owned(),
            price_minor: 1100,
            active,
        },
    )
    .await
    .expect("insert product");
    storage_contract::StorageTx::commit(tx)
        .await
        .expect("commit product");
}

async fn insert_variant(
    store: &storage_postgres::PgStore,
    id: Uuid,
    product_id: Uuid,
    sku: &str,
    size: &str,
    color: &str,
    active: bool,
) {
    let mut tx = storage_contract::StoragePort::begin(store)
        .await
        .expect("begin");
    <storage_postgres::PgTx as storage_contract::CatalogInventoryPort>::create_product_variants(
        &mut tx,
        &[storage_contract::ProductVariantRow {
            id,
            product_id,
            sku: sku.to_owned(),
            size: size.to_owned(),
            color: color.to_owned(),
            price_minor: None,
            active,
        }],
    )
    .await
    .expect("insert variant");
    storage_contract::StorageTx::commit(tx)
        .await
        .expect("commit variant");
}

async fn public_list(store: &storage_postgres::PgStore) -> Vec<Value> {
    let listed = oneshot(store, "GET", "/v1/store/products", None, None).await;
    assert_eq!(listed.status, 200);
    let rows: Value = serde_json::from_slice(&listed.body).expect("public list json");
    rows.as_array().expect("public product array").clone()
}

#[tokio::test]
async fn list_same_title_orders_by_id() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.read", "catalog.write"]).await;
    let vendor = create_vendor(&store, &cookie, "Fake Twin Stall").await;
    let smaller = Uuid::parse_str("00000000-0000-7000-8000-000000000011").expect("smaller id");
    let larger = Uuid::parse_str("00000000-0000-7000-8000-000000000012").expect("larger id");
    insert_product(
        &store,
        larger,
        vendor,
        "SKU-FAKE-TWIN-B",
        "Fake Twin Title",
        true,
    )
    .await;
    insert_product(
        &store,
        smaller,
        vendor,
        "SKU-FAKE-TWIN-A",
        "Fake Twin Title",
        true,
    )
    .await;

    let products = public_list(&store).await;
    assert_eq!(products.len(), 2, "same title stays two rows");
    assert_eq!(products[0]["id"], smaller.to_string());
    assert_eq!(products[1]["id"], larger.to_string());
    assert_eq!(products[0]["title"], "Fake Twin Title");
    assert_eq!(products[1]["title"], "Fake Twin Title");
}

#[tokio::test]
async fn list_orders_by_title_then_id() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.read", "catalog.write"]).await;
    let vendor = create_vendor(&store, &cookie, "Fake Order Stall").await;
    let zulu_id = Uuid::parse_str("00000000-0000-7000-8000-000000000021").expect("zulu id");
    let alpha_id = Uuid::parse_str("00000000-0000-7000-8000-000000000022").expect("alpha id");
    insert_product(&store, zulu_id, vendor, "SKU-FAKE-ZULU", "Zulu Fake", true).await;
    insert_product(
        &store,
        alpha_id,
        vendor,
        "SKU-FAKE-ALPHA",
        "Alpha Fake",
        true,
    )
    .await;

    let products = public_list(&store).await;
    let titles: Vec<&str> = products
        .iter()
        .map(|row| row["title"].as_str().expect("title"))
        .collect();
    assert_eq!(titles, vec!["Alpha Fake", "Zulu Fake"]);
}

#[tokio::test]
async fn list_empty_when_no_active_product() {
    let (store, _schema) = migrated_store().await;
    let products = public_list(&store).await;
    assert!(products.is_empty());
}

#[tokio::test]
async fn list_omits_inactive_variant_and_keeps_empty_variants() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.read", "catalog.write"]).await;
    let vendor = create_vendor(&store, &cookie, "Fake Variant Stall").await;

    let empty_id = Uuid::parse_str("00000000-0000-7000-8000-000000000031").expect("empty id");
    insert_product(
        &store,
        empty_id,
        vendor,
        "SKU-FAKE-EMPTY-VAR",
        "Fake Empty Variants",
        true,
    )
    .await;
    insert_variant(
        &store,
        Uuid::parse_str("00000000-0000-7000-8000-000000000041").expect("hidden only"),
        empty_id,
        "SKU-FAKE-EMPTY-VAR-M",
        "M",
        "Gray",
        false,
    )
    .await;

    let mixed_id = Uuid::parse_str("00000000-0000-7000-8000-000000000032").expect("mixed id");
    insert_product(
        &store,
        mixed_id,
        vendor,
        "SKU-FAKE-MIXED-VAR",
        "Fake Mixed Variants",
        true,
    )
    .await;
    let later_active =
        Uuid::parse_str("00000000-0000-7000-8000-000000000052").expect("later active");
    let earlier_active =
        Uuid::parse_str("00000000-0000-7000-8000-000000000051").expect("earlier active");
    insert_variant(
        &store,
        later_active,
        mixed_id,
        "SKU-FAKE-MIXED-VAR-L",
        "L",
        "Navy",
        true,
    )
    .await;
    insert_variant(
        &store,
        earlier_active,
        mixed_id,
        "SKU-FAKE-MIXED-VAR-S",
        "S",
        "Navy",
        true,
    )
    .await;
    insert_variant(
        &store,
        Uuid::parse_str("00000000-0000-7000-8000-000000000053").expect("hidden mixed"),
        mixed_id,
        "SKU-FAKE-MIXED-VAR-M",
        "M",
        "Navy",
        false,
    )
    .await;

    let products = public_list(&store).await;
    let empty = products
        .iter()
        .find(|row| row["id"] == empty_id.to_string())
        .expect("active product with no active variant");
    assert_eq!(empty["variants"], json!([]));

    let mixed = products
        .iter()
        .find(|row| row["id"] == mixed_id.to_string())
        .expect("mixed variants");
    let variant_ids: Vec<&str> = mixed["variants"]
        .as_array()
        .expect("variants")
        .iter()
        .map(|row| row["id"].as_str().expect("variant id"))
        .collect();
    assert_eq!(
        variant_ids,
        vec![
            earlier_active.to_string().as_str(),
            later_active.to_string().as_str()
        ]
    );
}

#[tokio::test]
async fn list_has_no_media_field() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.read", "catalog.write"]).await;
    let vendor = create_vendor(&store, &cookie, "Fake Media Stall").await;
    let created = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor,
                "sku": "SKU-FAKE-MEDIA-001",
                "title": "Fake Media Shirt",
                "currency": "USD",
                "price_minor": 1400
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201);
    let products = public_list(&store).await;
    assert_eq!(products.len(), 1);
    assert!(
        products[0]
            .as_object()
            .expect("product")
            .get("media")
            .is_none(),
        "public product has no media key"
    );
}

#[tokio::test]
async fn get_active_product() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.read", "catalog.write"]).await;
    let vendor = create_vendor(&store, &cookie, "Fake Read Stall").await;

    let created = oneshot(
        &store,
        "POST",
        "/v1/products",
        Some(&cookie),
        Some(
            &json!({
                "vendor_id": vendor,
                "sku": "SKU-FAKE-READ-001",
                "title": "Fake Read Shirt",
                "currency": "USD",
                "price_minor": 2200,
                "variants": [
                    {
                        "sku": "SKU-FAKE-READ-001-M-BLUE",
                        "size": "M",
                        "color": "Blue",
                        "price_minor": 2400
                    },
                    {
                        "sku": "SKU-FAKE-READ-001-L-BLUE",
                        "size": "L",
                        "color": "Blue"
                    }
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 201);
    let created_body: Value = serde_json::from_slice(&created.body).expect("created product");
    let product_id = created_body["id"].as_str().expect("product id");
    let created_variants = created_body["variants"]
        .as_array()
        .expect("created variants");
    let priced = created_variants
        .iter()
        .find(|variant| variant["sku"] == "SKU-FAKE-READ-001-M-BLUE")
        .expect("priced variant");
    let inherited = created_variants
        .iter()
        .find(|variant| variant["sku"] == "SKU-FAKE-READ-001-L-BLUE")
        .expect("null price variant");
    let priced_id = priced["id"].as_str().expect("priced id").to_owned();
    let inherited_id = inherited["id"].as_str().expect("inherited id").to_owned();
    let mut expected_ids = vec![priced_id.clone(), inherited_id.clone()];
    expected_ids.sort();

    let path = format!("/v1/store/products/{product_id}");
    let shown = oneshot(&store, "GET", &path, None, None).await;
    assert_eq!(shown.status, 200);
    let product: Value = serde_json::from_slice(&shown.body).expect("public product json");
    assert_public_product_fields(&product);
    assert_eq!(product["id"], product_id);
    assert_eq!(product["vendor_id"], vendor.to_string());
    assert_eq!(product["title"], "Fake Read Shirt");
    assert_eq!(product["currency"], "USD");
    assert_eq!(product["price_minor"], 2200);

    let variants = product["variants"].as_array().expect("public variants");
    let variant_ids: Vec<&str> = variants
        .iter()
        .map(|variant| variant["id"].as_str().expect("variant id"))
        .collect();
    assert_eq!(
        variant_ids,
        expected_ids.iter().map(String::as_str).collect::<Vec<_>>()
    );

    let public_priced = variants
        .iter()
        .find(|variant| variant["id"] == priced_id)
        .expect("public priced variant");
    assert_eq!(public_priced["price_minor"], 2400);
    assert_eq!(public_priced["size"], "M");
    assert_eq!(public_priced["color"], "Blue");

    let public_inherited = variants
        .iter()
        .find(|variant| variant["id"] == inherited_id)
        .expect("public inherited variant");
    assert_eq!(public_inherited["price_minor"], 2200);
    assert_eq!(public_inherited["size"], "L");

    let with_cookie = oneshot(&store, "GET", &path, Some(&cookie), None).await;
    assert_eq!(with_cookie.status, 200);
    let cookie_product: Value =
        serde_json::from_slice(&with_cookie.body).expect("cookie public product");
    assert_public_product_fields(&cookie_product);
    assert_eq!(cookie_product["id"], product_id);
}

async fn vendor_staff(
    store: &storage_postgres::PgStore,
    hq_cookie: &str,
    vendor_id: Uuid,
    permissions: &[&str],
) -> String {
    let address = format!("vendor-store-{}@example.test", Uuid::now_v7().simple());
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

#[tokio::test]
async fn hidden_product_404() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.write"]).await;
    let vendor = create_vendor(&store, &cookie, "Fake Hidden Stall").await;
    let inactive_id = Uuid::parse_str("00000000-0000-7000-8000-000000000061").expect("inactive id");
    insert_product(
        &store,
        inactive_id,
        vendor,
        "SKU-FAKE-INACTIVE-GET",
        "Fake Inactive Read",
        false,
    )
    .await;

    let missing_id = Uuid::parse_str("00000000-0000-7000-8000-000000000062").expect("missing id");
    let hidden = oneshot(
        &store,
        "GET",
        &format!("/v1/store/products/{inactive_id}"),
        None,
        None,
    )
    .await;
    let missing = oneshot(
        &store,
        "GET",
        &format!("/v1/store/products/{missing_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(hidden.status, 404);
    assert_eq!(missing.status, 404);
    assert!(hidden.body.is_empty(), "inactive product body stays empty");
    assert!(missing.body.is_empty(), "missing product body stays empty");
    assert_eq!(hidden.body, missing.body);
}

#[tokio::test]
async fn get_omits_inactive_variant() {
    let (store, _schema) = migrated_store().await;
    let cookie = headquarters(&store, &["vendor.create", "catalog.write"]).await;
    let vendor = create_vendor(&store, &cookie, "Fake Variant Read Stall").await;
    let product_id = Uuid::parse_str("00000000-0000-7000-8000-000000000071").expect("product id");
    insert_product(
        &store,
        product_id,
        vendor,
        "SKU-FAKE-ONLY-HIDDEN-VAR",
        "Fake Hidden Variant Product",
        true,
    )
    .await;
    insert_variant(
        &store,
        Uuid::parse_str("00000000-0000-7000-8000-000000000072").expect("inactive variant"),
        product_id,
        "SKU-FAKE-ONLY-HIDDEN-VAR-M",
        "M",
        "Gray",
        false,
    )
    .await;

    let shown = oneshot(
        &store,
        "GET",
        &format!("/v1/store/products/{product_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(shown.status, 200);
    let product: Value = serde_json::from_slice(&shown.body).expect("public product");
    assert_public_product_fields(&product);
    assert_eq!(product["variants"], json!([]));
}

#[tokio::test]
async fn staff_get_still_returns_inactive() {
    let (store, _schema) = migrated_store().await;
    let hq = headquarters(
        &store,
        &[
            "vendor.create",
            "vendor_employee.create",
            "catalog.read",
            "catalog.write",
        ],
    )
    .await;
    let vendor = create_vendor(&store, &hq, "Fake Staff Read Stall").await;
    let inactive_id = Uuid::parse_str("00000000-0000-7000-8000-000000000081").expect("inactive id");
    insert_product(
        &store,
        inactive_id,
        vendor,
        "SKU-FAKE-STAFF-INACTIVE",
        "Fake Staff Inactive",
        false,
    )
    .await;

    let path = format!("/v1/products/{inactive_id}");
    let anonymous = oneshot(&store, "GET", &path, None, None).await;
    assert_eq!(anonymous.status, 401);

    let staff = vendor_staff(&store, &hq, vendor, &["catalog.read"]).await;
    let shown = oneshot(&store, "GET", &path, Some(&staff), None).await;
    assert_eq!(shown.status, 200);
    let product: Value = serde_json::from_slice(&shown.body).expect("staff product");
    assert_eq!(product["sku"], "SKU-FAKE-STAFF-INACTIVE");
    assert_eq!(product["active"], false);
}
