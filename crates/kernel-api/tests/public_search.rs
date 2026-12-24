//! Public catalog search, filtering, sorting, and pagination tests against real Postgres.

mod common;

use common::{migrated_store, oneshot, oneshot_bootstrap, session_cookie};
use serde_json::{Value, json};
use storage_contract::{
    CatalogInventoryPort, ProductRow, ProductVariantRow, StoragePort, StorageTx,
};
use uuid::Uuid;

const PASSWORD: &str = "correct-horse-battery-staple";

async fn headquarters(store: &storage_postgres::PgStore) -> String {
    let address = format!("hq-search-{}@example.test", Uuid::now_v7().simple());
    let opened = oneshot_bootstrap(
        store,
        "POST",
        "/v1/vendors/placeholder/employees",
        Some(
            &json!({
                "email": address,
                "password": PASSWORD,
                "scope": "hq",
                "permissions": ["vendor.create", "catalog.write"],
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
    assert_eq!(created.status, 201);
    let body: Value = serde_json::from_slice(&created.body).expect("vendor json");
    Uuid::parse_str(body["id"].as_str().expect("vendor id")).expect("vendor uuid")
}

async fn seed_product(
    store: &storage_postgres::PgStore,
    vendor_id: Uuid,
    sku: &str,
    title: &str,
    currency: &str,
    price_minor: i64,
    active: bool,
) -> Uuid {
    let id = Uuid::now_v7();
    let row = ProductRow {
        id,
        vendor_id,
        sku: sku.to_string(),
        title: title.to_string(),
        currency: currency.to_string(),
        price_minor,
        active,
        tax_code: None,
    };
    let mut tx = store.begin().await.expect("begin");
    <storage_postgres::PgTx as CatalogInventoryPort>::create_product(&mut tx, &row)
        .await
        .expect("create product");
    tx.commit().await.expect("commit");
    id
}

async fn seed_variant(
    store: &storage_postgres::PgStore,
    product_id: Uuid,
    sku: &str,
    size: &str,
    color: &str,
    price_minor: Option<i64>,
    active: bool,
) -> Uuid {
    let id = Uuid::now_v7();
    let row = ProductVariantRow {
        id,
        product_id,
        sku: sku.to_string(),
        size: size.to_string(),
        color: color.to_string(),
        price_minor,
        active,
    };
    let mut tx = store.begin().await.expect("begin");
    <storage_postgres::PgTx as CatalogInventoryPort>::create_product_variants(&mut tx, &[row])
        .await
        .expect("create variant");
    tx.commit().await.expect("commit");
    id
}

async fn fetch_titles(store: &storage_postgres::PgStore, path: &str) -> Vec<String> {
    let resp = oneshot(store, "GET", path, None, None).await;
    assert_eq!(
        resp.status,
        200,
        "GET {path} failed: {}",
        String::from_utf8_lossy(&resp.body)
    );
    let rows: Vec<Value> = serde_json::from_slice(&resp.body).expect("json array");
    rows.into_iter()
        .map(|row| row["title"].as_str().expect("title").to_string())
        .collect()
}

#[tokio::test]
async fn keyword_search_matches_title_and_active_variants_only_and_escapes_wildcards() {
    let (store, _guard) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let vendor_id = create_vendor(&store, &cookie, "Search Atelier").await;

    let coat_id = seed_product(
        &store,
        vendor_id,
        "SECRET-SKU-999",
        "Atelier Linen Coat",
        "USD",
        12_500,
        true,
    )
    .await;
    seed_variant(
        &store,
        coat_id,
        "COAT-OBS",
        "XL",
        "Obsidian",
        Some(14_000),
        true,
    )
    .await;
    seed_variant(
        &store,
        coat_id,
        "COAT-HID",
        "XXS",
        "HiddenCrimson",
        Some(15_000),
        false,
    )
    .await;

    seed_product(
        &store,
        vendor_id,
        "PCT-SKU",
        "100% Cotton Tee",
        "USD",
        3_500,
        true,
    )
    .await;
    seed_product(
        &store,
        vendor_id,
        "INACT-SKU",
        "Inactive Linen Jacket",
        "USD",
        9_000,
        false,
    )
    .await;

    // Matches title case-insensitively and hides inactive product.
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?q=linen").await,
        vec!["Atelier Linen Coat"]
    );

    // Matches active variant color and size.
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?q=obsidian").await,
        vec!["Atelier Linen Coat"]
    );
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?q=xl").await,
        vec!["Atelier Linen Coat"]
    );

    // Never matches inactive variant attributes or private SKU.
    assert!(
        fetch_titles(&store, "/v1/store/products?q=HiddenCrimson")
            .await
            .is_empty()
    );
    assert!(
        fetch_titles(&store, "/v1/store/products?q=SECRET-SKU-999")
            .await
            .is_empty()
    );

    // Wildcard characters (% and _) are escaped literally.
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?q=100%25").await,
        vec!["100% Cotton Tee"]
    );
    assert!(
        fetch_titles(&store, "/v1/store/products?q=_")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn currency_price_range_sort_and_pagination_work_deterministically() {
    let (store, _guard) = migrated_store().await;
    let cookie = headquarters(&store).await;
    let vendor_id = create_vendor(&store, &cookie, "Filter House").await;

    // Simple USD product at 2800.
    seed_product(
        &store,
        vendor_id,
        "CUP-1",
        "Espresso Cup",
        "USD",
        2_800,
        true,
    )
    .await;

    // Multi-variant USD product: options at 1000 and 10000 (gap in 4000..6000).
    let jacket_id = seed_product(
        &store,
        vendor_id,
        "JKT-1",
        "Merino Jacket",
        "USD",
        5_000,
        true,
    )
    .await;
    seed_variant(&store, jacket_id, "JKT-S", "S", "Sand", Some(1_000), true).await;
    seed_variant(&store, jacket_id, "JKT-L", "L", "Slate", Some(10_000), true).await;

    // Simple USD product at 5000.
    seed_product(
        &store,
        vendor_id,
        "BAG-1",
        "Canvas Tote",
        "USD",
        5_000,
        true,
    )
    .await;

    // EUR product at 4500.
    seed_product(
        &store,
        vendor_id,
        "MUG-EUR",
        "Porcelain Mug",
        "EUR",
        4_500,
        true,
    )
    .await;

    // Currency filter (case-insensitive input).
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?currency=eur").await,
        vec!["Porcelain Mug"]
    );

    // Exact option-level price range: 4000..6000 excludes Merino Jacket (variants 1000 & 10000)
    // and includes Canvas Tote (5000) and Porcelain Mug (4500).
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?min_price=4000&max_price=6000").await,
        vec!["Canvas Tote", "Porcelain Mug"]
    );

    // Sort by price_asc uses effective min option price (Merino Jacket=1000, Cup=2800, Mug=4500, Tote=5000).
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?sort=price_asc").await,
        vec![
            "Merino Jacket",
            "Espresso Cup",
            "Porcelain Mug",
            "Canvas Tote"
        ]
    );

    // Sort by price_desc uses effective max option price (Merino Jacket=10000, Tote=5000, Mug=4500, Cup=2800).
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?sort=price_desc").await,
        vec![
            "Merino Jacket",
            "Canvas Tote",
            "Porcelain Mug",
            "Espresso Cup"
        ]
    );

    // Pagination with limit & offset preserves deterministic ordering.
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?sort=title&limit=2&offset=0").await,
        vec!["Canvas Tote", "Espresso Cup"]
    );
    assert_eq!(
        fetch_titles(&store, "/v1/store/products?sort=title&limit=2&offset=2").await,
        vec!["Merino Jacket", "Porcelain Mug"]
    );
    assert!(
        fetch_titles(&store, "/v1/store/products?sort=title&limit=2&offset=10")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn invalid_query_parameters_return_400() {
    let (store, _guard) = migrated_store().await;
    let long_q = "a".repeat(121);
    let long_path = format!("/v1/store/products?q={long_q}");

    for path in [
        long_path.as_str(),
        "/v1/store/products?currency=US",
        "/v1/store/products?currency=US1",
        "/v1/store/products?min_price=-1",
        "/v1/store/products?max_price=abc",
        "/v1/store/products?min_price=5000&max_price=1000",
        "/v1/store/products?sort=newest",
        "/v1/store/products?limit=0",
        "/v1/store/products?limit=101",
        "/v1/store/products?offset=-5",
    ] {
        let resp = oneshot(&store, "GET", path, None, None).await;
        assert_eq!(resp.status, 400, "expected 400 for {path}");
        let body: Value = serde_json::from_slice(&resp.body).expect("error json");
        assert!(body["error"].is_string(), "error string for {path}");
    }
}
