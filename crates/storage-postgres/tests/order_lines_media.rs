//! Draft orders, order lines, and product media metadata against real Postgres.
//!
//! Every catalog row here uses obviously fake identifiers and SKUs. Media bytes are
//! not stored in the database, so only metadata rows are exercised.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use sqlx::Connection;
use sqlx::Row;
use sqlx::postgres::PgConnection;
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
        tax_code: None,
    }
}

fn fake_warehouse(vendor_id: Uuid) -> WarehouseRow {
    WarehouseRow {
        id: Uuid::now_v7(),
        vendor_id,
        code: format!("WH-{}", fake_id()),
        name: "Fake warehouse".to_owned(),
        state_code: None,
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
        refunded_minor: 0,
        guest_email: None,
        ship_to_state_code: None,
        tax_provider: None,
        payment_provider: None,
        provider_order_id: None,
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
        discount_minor: 0,
        tax_minor: 0,
        cgst_minor: 0,
        sgst_minor: 0,
        utgst_minor: 0,
        igst_minor: 0,
        hsn_code: None,
        tax_rate_bps: 0,
        tax_provider: None,
    }
}

async fn seed_line_order(
    store: &PgStore,
    state_after: Option<(&str, Option<&str>)>,
) -> (OrderRow, OrderLineRow) {
    let vendor_id = Uuid::now_v7();
    let product = fake_product(vendor_id, 500);
    let warehouse = fake_warehouse(vendor_id);
    let order = draft_order(vendor_id);
    let stored = line(order.id, &product, &warehouse, 1, 500, None);

    let mut tx = StoragePort::begin(store)
        .await
        .unwrap_or_else(|e| panic!("begin seed: {e}"));
    CatalogInventoryPort::create_product(&mut tx, &product)
        .await
        .unwrap_or_else(|e| panic!("create product: {e}"));
    CatalogInventoryPort::create_warehouse(&mut tx, &warehouse)
        .await
        .unwrap_or_else(|e| panic!("create warehouse: {e}"));
    let created = OrderOutboxPort::create_order(&mut tx, &order)
        .await
        .unwrap_or_else(|e| panic!("create order: {e}"));
    OrderOutboxPort::insert_order_line(&mut tx, &stored)
        .await
        .unwrap_or_else(|e| panic!("insert line: {e}"));
    let order = if let Some((next_state, fulfillment_ref)) = state_after {
        OrderOutboxPort::transition_order_state(
            &mut tx,
            storage_contract::OrderTransition {
                id: created.id,
                expected_state: "draft",
                next_state,
                payment_ref: None,
                fulfillment_ref,
                authorize_idempotency_key: None,
                pay_idempotency_key: None,
                fulfill_idempotency_key: None,
            },
        )
        .await
        .unwrap_or_else(|e| panic!("transition: {e}"))
        .unwrap_or_else(|| panic!("draft order must transition"))
    } else {
        created
    };
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit seed: {e}"));
    (order, stored)
}

#[tokio::test]
async fn line_fulfillment_columns_round_trip_and_backfill_only_fulfilled_orders() {
    let (_schema, store) = migrated_store().await;
    let (order, inserted) = seed_line_order(&store, None).await;

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin read: {e}"));
    let listed = OrderOutboxPort::list_order_lines(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("list lines: {e}"));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].fulfillment_state, "open");
    assert_eq!(listed[0].fulfillment_ref, None);
    assert_eq!(listed[0].fulfilled_at, None);

    let marked =
        OrderOutboxPort::fulfill_open_line(&mut tx, order.id, inserted.id, "MANUAL-LINE-STORE")
            .await
            .unwrap_or_else(|e| panic!("fulfill line: {e}"))
            .unwrap_or_else(|| panic!("open line must fulfill"));
    assert_eq!(marked.fulfillment_state, "fulfilled");
    assert_eq!(marked.fulfillment_ref.as_deref(), Some("MANUAL-LINE-STORE"));
    assert!(marked.fulfilled_at.is_some());
    let reread = OrderOutboxPort::list_order_lines(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("reread lines: {e}"));
    assert_eq!(reread, vec![marked]);
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit fulfill: {e}"));

    let (fulfilled_order, fulfilled_line) =
        seed_line_order(&store, Some(("fulfilled", Some("SHIP-BACKFILL")))).await;
    let (paid_order, paid_line) = seed_line_order(&store, Some(("paid", None))).await;

    sqlx::query(
        "UPDATE order_lines \
         SET fulfillment_state = 'fulfilled', \
             fulfillment_ref = orders.fulfillment_ref, \
             fulfilled_at = orders.updated_at \
         FROM orders \
         WHERE order_lines.order_id = orders.id \
           AND orders.state = 'fulfilled'",
    )
    .execute(store.pool())
    .await
    .unwrap_or_else(|e| panic!("backfill: {e}"));

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin backfill read: {e}"));
    let fulfilled_lines = OrderOutboxPort::list_order_lines(&mut tx, fulfilled_order.id)
        .await
        .unwrap_or_else(|e| panic!("list fulfilled lines: {e}"));
    assert_eq!(fulfilled_lines[0].id, fulfilled_line.id);
    assert_eq!(fulfilled_lines[0].fulfillment_state, "fulfilled");
    assert_eq!(
        fulfilled_lines[0].fulfillment_ref.as_deref(),
        Some("SHIP-BACKFILL")
    );
    assert!(fulfilled_lines[0].fulfilled_at.is_some());

    let paid_lines = OrderOutboxPort::list_order_lines(&mut tx, paid_order.id)
        .await
        .unwrap_or_else(|e| panic!("list paid lines: {e}"));
    assert_eq!(paid_lines[0].id, paid_line.id);
    assert_eq!(paid_lines[0].fulfillment_state, "open");
    assert_eq!(paid_lines[0].fulfillment_ref, None);
    assert_eq!(paid_lines[0].fulfilled_at, None);
    StorageTx::rollback(tx)
        .await
        .unwrap_or_else(|e| panic!("rollback backfill read: {e}"));

    let (draft_order, draft_line) = seed_line_order(&store, None).await;
    let (cancelled_order, cancelled_line) =
        seed_line_order(&store, Some(("cancelled", None))).await;

    sqlx::query(
        "UPDATE order_lines \
         SET fulfillment_state = 'fulfilled', \
             fulfillment_ref = orders.fulfillment_ref, \
             fulfilled_at = orders.updated_at \
         FROM orders \
         WHERE order_lines.order_id = orders.id \
           AND orders.state = 'fulfilled'",
    )
    .execute(store.pool())
    .await
    .unwrap_or_else(|e| panic!("backfill open states: {e}"));

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin open-state read: {e}"));
    let draft_lines = OrderOutboxPort::list_order_lines(&mut tx, draft_order.id)
        .await
        .unwrap_or_else(|e| panic!("list draft lines: {e}"));
    assert_eq!(draft_lines[0].id, draft_line.id);
    assert_eq!(draft_lines[0].fulfillment_state, "open");
    assert_eq!(draft_lines[0].fulfillment_ref, None);
    assert_eq!(draft_lines[0].fulfilled_at, None);

    let cancelled_lines = OrderOutboxPort::list_order_lines(&mut tx, cancelled_order.id)
        .await
        .unwrap_or_else(|e| panic!("list cancelled lines: {e}"));
    assert_eq!(cancelled_lines[0].id, cancelled_line.id);
    assert_eq!(cancelled_lines[0].fulfillment_state, "open");
    assert_eq!(cancelled_lines[0].fulfillment_ref, None);
    assert_eq!(cancelled_lines[0].fulfilled_at, None);
    StorageTx::rollback(tx)
        .await
        .unwrap_or_else(|e| panic!("rollback open-state read: {e}"));
}

#[tokio::test]
async fn migration_0014_backfills_lines_that_existed_before_the_migration() {
    let url = require_database_url();
    let schema = SchemaGuard::create().await;
    let mut conn = PgConnection::connect(&url)
        .await
        .unwrap_or_else(|e| panic!("connect: {e}"));
    let search_path = format!("SET search_path TO \"{}\"", schema.name());
    // SAFETY: SchemaGuard names are ascii alphanumeric plus underscore.
    sqlx::raw_sql(sqlx::AssertSqlSafe(search_path))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("search_path: {e}"));

    let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&migrations)
        .unwrap_or_else(|e| panic!("read migrations: {e}"))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("migration entry: {e}"))
                .path()
        })
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("sql"))
        .collect();
    files.sort();
    let migration = files
        .iter()
        .find(|path| {
            path.file_name().and_then(|name| name.to_str()) == Some("0014_line_fulfillment.sql")
        })
        .cloned()
        .unwrap_or_else(|| panic!("0014 migration must exist"));
    for path in files.iter().filter(|path| *path < &migration) {
        let sql = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        // SAFETY: migration files are the committed schema scripts.
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("apply {}: {e}", path.display()));
    }

    let vendor_id = Uuid::now_v7();
    let product_id = Uuid::now_v7();
    let warehouse_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO products (id, vendor_id, sku, title, currency, price_minor, active) \
         VALUES ($1, $2, $3, 'Fake backfill product', 'USD', 500, true)",
    )
    .bind(product_id)
    .bind(vendor_id)
    .bind(format!("SKU-{}", fake_id()))
    .execute(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("insert product: {e}"));
    sqlx::query(
        "INSERT INTO catalog_warehouses (id, vendor_id, code, name) \
         VALUES ($1, $2, $3, 'Fake backfill warehouse')",
    )
    .bind(warehouse_id)
    .bind(vendor_id)
    .bind(format!("WH-{}", fake_id()))
    .execute(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("insert warehouse: {e}"));

    let fulfilled_order = Uuid::now_v7();
    let paid_order = Uuid::now_v7();
    let fulfilled_line = Uuid::now_v7();
    let paid_line = Uuid::now_v7();
    for (order_id, state, fulfillment_ref) in [
        (fulfilled_order, "fulfilled", Some("SHIP-PRE-0014")),
        (paid_order, "paid", None),
    ] {
        sqlx::query(
            "INSERT INTO orders (id, vendor_id, currency, subtotal_minor, tax_minor, total_minor, state, fulfillment_ref, idempotency_key) \
             VALUES ($1, $2, 'USD', 500, 50, 550, $3, $4, $5)",
        )
        .bind(order_id)
        .bind(vendor_id)
        .bind(state)
        .bind(fulfillment_ref)
        .bind(format!("pre-0014-{}", fake_id()))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("insert {state} order: {e}"));
    }
    for (line_id, order_id) in [(fulfilled_line, fulfilled_order), (paid_line, paid_order)] {
        sqlx::query(
            "INSERT INTO order_lines (id, order_id, product_id, warehouse_id, quantity, unit_price_minor, line_subtotal_minor) \
             VALUES ($1, $2, $3, $4, 1, 500, 500)",
        )
        .bind(line_id)
        .bind(order_id)
        .bind(product_id)
        .bind(warehouse_id)
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("insert pre-migration line: {e}"));
    }

    let sql = std::fs::read_to_string(&migration).unwrap_or_else(|e| panic!("read 0014: {e}"));
    // SAFETY: 0014 is the committed additive migration.
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("apply 0014: {e}"));

    let fulfilled = sqlx::query(
        "SELECT fulfillment_state, fulfillment_ref, fulfilled_at FROM order_lines WHERE id = $1",
    )
    .bind(fulfilled_line)
    .fetch_one(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("read fulfilled line: {e}"));
    assert_eq!(fulfilled.get::<String, _>("fulfillment_state"), "fulfilled");
    assert_eq!(
        fulfilled
            .get::<Option<String>, _>("fulfillment_ref")
            .as_deref(),
        Some("SHIP-PRE-0014")
    );
    assert!(
        fulfilled
            .get::<Option<time::OffsetDateTime>, _>("fulfilled_at")
            .is_some()
    );

    let paid = sqlx::query(
        "SELECT fulfillment_state, fulfillment_ref, fulfilled_at FROM order_lines WHERE id = $1",
    )
    .bind(paid_line)
    .fetch_one(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("read paid line: {e}"));
    assert_eq!(paid.get::<String, _>("fulfillment_state"), "open");
    assert_eq!(paid.get::<Option<String>, _>("fulfillment_ref"), None);
    assert_eq!(
        paid.get::<Option<time::OffsetDateTime>, _>("fulfilled_at"),
        None
    );
}
