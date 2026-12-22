//! Draft orders, order lines, and product media metadata against real Postgres.
//!
//! Every catalog row here uses obviously fake identifiers and SKUs. Media bytes are
//! not stored in the database, so only metadata rows are exercised.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use storage_contract::{
    CatalogInventoryPort, OrderLineRow, OrderOutboxPort, OrderRow, PersistError, ProductMediaRow,
    ProductRow, ReserveOutcome, StockReservationRow, StoragePort, StorageTx, WarehouseRow,
};
use storage_postgres::PgStore;
use time::OffsetDateTime;
use uuid::Uuid;

/// Postgres stores microseconds, so truncate before comparing round-tripped values.
fn now_micros() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    now.replace_nanosecond(now.microsecond() * 1_000)
        .unwrap_or_else(|e| panic!("truncate timestamp: {e}"))
}

async fn migrated_store() -> (SchemaGuard, PgStore) {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let store = PgStore::connect_with_schema(&url, schema.name())
        .await
        .unwrap_or_else(|e| panic!("connect: {e}"));
    store
        .migrate()
        .await
        .unwrap_or_else(|e| panic!("migrate: {e}"));
    (schema, store)
}

fn fake_product(vendor_id: Uuid, price_minor: i64) -> ProductRow {
    ProductRow {
        id: Uuid::now_v7(),
        vendor_id,
        sku: format!("SKU-{}", fake_id()),
        title: "Fake product".to_owned(),
        currency: "USD".to_owned(),
        price_minor,
        active: true,
    }
}

fn fake_warehouse(vendor_id: Uuid) -> WarehouseRow {
    WarehouseRow {
        id: Uuid::now_v7(),
        vendor_id,
        code: format!("WH-{}", fake_id()),
        name: "Fake warehouse".to_owned(),
    }
}

fn draft_order(vendor_id: Uuid) -> OrderRow {
    OrderRow {
        id: Uuid::now_v7(),
        vendor_id,
        warehouse_id: None,
        product_id: None,
        quantity: None,
        currency: "USD".to_owned(),
        subtotal_minor: 0,
        tax_minor: 0,
        tax_lines: serde_json::json!([]),
        total_minor: 0,
        reservation_id: None,
        state: "draft".to_owned(),
        payment_ref: None,
        fulfillment_ref: None,
        idempotency_key: format!("draft-{}", fake_id()),
        authorize_idempotency_key: None,
        pay_idempotency_key: None,
        fulfill_idempotency_key: None,
        tax_bps: 1000,
        place_idempotency_key: None,
        promotion_id: None,
        discount_minor: 0,
        shipping_minor: 0,
        shipping_quote_id: None,
    }
}

#[tokio::test]
async fn draft_order_round_trips_with_null_legacy_scalars_and_default_tax_bps() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let order = draft_order(vendor_id);

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    let created = OrderOutboxPort::create_order(&mut tx, &order)
        .await
        .unwrap_or_else(|e| panic!("create draft: {e}"));
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));

    assert_eq!(created.state, "draft");
    assert_eq!(created.warehouse_id, None);
    assert_eq!(created.product_id, None);
    assert_eq!(created.quantity, None);
    assert_eq!(created.reservation_id, None);
    assert_eq!(created.tax_bps, 1000);
    assert_eq!(created.place_idempotency_key, None);

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin read: {e}"));
    let loaded = OrderOutboxPort::get_order(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("get draft: {e}"))
        .unwrap_or_else(|| panic!("draft order must be readable"));
    assert_eq!(loaded, created);
    // Roll back explicitly: an open transaction would block SchemaGuard's DROP SCHEMA.
    StorageTx::rollback(tx)
        .await
        .unwrap_or_else(|e| panic!("rollback read: {e}"));
}

#[tokio::test]
async fn order_lines_insert_list_and_replace_per_order() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let product = fake_product(vendor_id, 500);
    let warehouse = fake_warehouse(vendor_id);
    let order = draft_order(vendor_id);

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    CatalogInventoryPort::create_product(&mut tx, &product)
        .await
        .unwrap_or_else(|e| panic!("create product: {e}"));
    CatalogInventoryPort::create_warehouse(&mut tx, &warehouse)
        .await
        .unwrap_or_else(|e| panic!("create warehouse: {e}"));
    OrderOutboxPort::create_order(&mut tx, &order)
        .await
        .unwrap_or_else(|e| panic!("create draft: {e}"));

    let first = line(order.id, &product, &warehouse, 2, 500, None);
    OrderOutboxPort::insert_order_line(&mut tx, &first)
        .await
        .unwrap_or_else(|e| panic!("insert line: {e}"));
    let listed = OrderOutboxPort::list_order_lines(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("list lines: {e}"));
    assert_eq!(listed, vec![first.clone()]);

    let replacement_a = line(order.id, &product, &warehouse, 1, 500, None);
    let replacement_b = line(order.id, &product, &warehouse, 3, 250, None);
    OrderOutboxPort::replace_order_lines(
        &mut tx,
        order.id,
        &[replacement_a.clone(), replacement_b.clone()],
    )
    .await
    .unwrap_or_else(|e| panic!("replace lines: {e}"));
    let replaced = OrderOutboxPort::list_order_lines(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("list replaced lines: {e}"));
    let mut expected = vec![replacement_a, replacement_b];
    expected.sort_by_key(|l| l.id);
    assert_eq!(replaced, expected, "replace must drop the old line");
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));
}

#[tokio::test]
async fn legacy_one_line_order_keeps_scalar_projection_and_reservation() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let product = fake_product(vendor_id, 500);
    let warehouse = fake_warehouse(vendor_id);

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    CatalogInventoryPort::create_product(&mut tx, &product)
        .await
        .unwrap_or_else(|e| panic!("create product: {e}"));
    CatalogInventoryPort::create_warehouse(&mut tx, &warehouse)
        .await
        .unwrap_or_else(|e| panic!("create warehouse: {e}"));
    CatalogInventoryPort::set_inventory_on_hand(&mut tx, warehouse.id, product.id, 10)
        .await
        .unwrap_or_else(|e| panic!("set inventory: {e}"));
    let reservation = StockReservationRow {
        id: Uuid::now_v7(),
        warehouse_id: warehouse.id,
        product_id: product.id,
        quantity: 2,
        status: "active".to_owned(),
        idempotency_key: format!("res-{}", fake_id()),
        expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
    };
    let outcome = CatalogInventoryPort::reserve_stock(&mut tx, &reservation)
        .await
        .unwrap_or_else(|e| panic!("reserve: {e}"));
    assert!(matches!(outcome, ReserveOutcome::Reserved(_)));

    let mut order = draft_order(vendor_id);
    order.state = "pending".to_owned();
    order.warehouse_id = Some(warehouse.id);
    order.product_id = Some(product.id);
    order.quantity = Some(2);
    order.reservation_id = Some(reservation.id);
    order.subtotal_minor = 1000;
    order.total_minor = 1100;
    order.tax_minor = 100;
    let created = OrderOutboxPort::create_order(&mut tx, &order)
        .await
        .unwrap_or_else(|e| panic!("create pending order: {e}"));
    assert_eq!(created.warehouse_id, Some(warehouse.id));
    assert_eq!(created.product_id, Some(product.id));
    assert_eq!(created.quantity, Some(2));
    assert_eq!(created.reservation_id, Some(reservation.id));
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));
}

#[tokio::test]
async fn product_media_metadata_round_trips_without_touching_price_or_inventory() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let product = fake_product(vendor_id, 500);
    let other = fake_product(vendor_id, 700);
    let media = ProductMediaRow {
        id: Uuid::now_v7(),
        product_id: product.id,
        content_type: "image/png".to_owned(),
        byte_size: 4,
        checksum: "a".repeat(64),
        storage_key: format!("media/{}", fake_id()),
        idempotency_key: None,
        created_at: now_micros(),
    };

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    CatalogInventoryPort::create_product(&mut tx, &product)
        .await
        .unwrap_or_else(|e| panic!("create product: {e}"));
    CatalogInventoryPort::create_product(&mut tx, &other)
        .await
        .unwrap_or_else(|e| panic!("create other product: {e}"));
    CatalogInventoryPort::insert_product_media(&mut tx, &media)
        .await
        .unwrap_or_else(|e| panic!("insert media: {e}"));

    let listed = CatalogInventoryPort::list_product_media(&mut tx, product.id)
        .await
        .unwrap_or_else(|e| panic!("list media: {e}"));
    assert_eq!(listed, vec![media.clone()]);

    let found = CatalogInventoryPort::find_product_media(&mut tx, product.id, media.id)
        .await
        .unwrap_or_else(|e| panic!("find media: {e}"));
    assert_eq!(found, Some(media.clone()));

    let wrong_product = CatalogInventoryPort::find_product_media(&mut tx, other.id, media.id)
        .await
        .unwrap_or_else(|e| panic!("find media under other product: {e}"));
    assert_eq!(
        wrong_product, None,
        "media lookup must be scoped to its product"
    );

    let price_after = CatalogInventoryPort::find_product(&mut tx, product.id)
        .await
        .unwrap_or_else(|e| panic!("find product: {e}"))
        .unwrap_or_else(|| panic!("product must exist"));
    assert_eq!(price_after.price_minor, 500, "media must not change price");

    let level = CatalogInventoryPort::get_inventory_level(&mut tx, Uuid::now_v7(), product.id)
        .await
        .unwrap_or_else(|e| panic!("inventory lookup: {e}"));
    assert_eq!(level, None, "media must not create inventory rows");
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));
}

#[tokio::test]
async fn product_media_checksum_must_be_sha256_hex() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let product = fake_product(vendor_id, 500);
    let bad = ProductMediaRow {
        id: Uuid::now_v7(),
        product_id: product.id,
        content_type: "image/png".to_owned(),
        byte_size: 4,
        checksum: "not-a-digest".to_owned(),
        storage_key: format!("media/{}", fake_id()),
        idempotency_key: None,
        created_at: now_micros(),
    };

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    CatalogInventoryPort::create_product(&mut tx, &product)
        .await
        .unwrap_or_else(|e| panic!("create product: {e}"));
    let result: Result<(), PersistError> =
        CatalogInventoryPort::insert_product_media(&mut tx, &bad).await;
    assert!(
        result.is_err(),
        "a non-SHA-256 checksum must be rejected by the database"
    );
    StorageTx::rollback(tx)
        .await
        .unwrap_or_else(|e| panic!("rollback after rejected write: {e}"));
}

fn line(
    order_id: Uuid,
    product: &ProductRow,
    warehouse: &WarehouseRow,
    quantity: i64,
    unit_price_minor: i64,
    reservation_id: Option<Uuid>,
) -> OrderLineRow {
    OrderLineRow {
        id: Uuid::now_v7(),
        order_id,
        product_id: product.id,
        variant_id: None,
        warehouse_id: warehouse.id,
        quantity,
        unit_price_minor,
        line_subtotal_minor: unit_price_minor * quantity,
        reservation_id,
        fulfillment_state: "open".to_owned(),
        fulfillment_ref: None,
        fulfilled_at: None,
    }
}
