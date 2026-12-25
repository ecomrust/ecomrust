//! Promotion rows and additive order money defaults against real Postgres.
//!
//! Every row uses obviously fake identifiers.

mod common;

use common::{SchemaGuard, fake_id, require_database_url};
use sqlx::Connection;
use sqlx::Row;
use sqlx::postgres::PgConnection;
use storage_contract::{
    OrderOutboxPort, OrderRow, PromotionRow, PromotionShippingPort, ShippingQuoteRow,
    ShippingRateRow, StoragePort, StorageTx,
};
use storage_postgres::PgStore;
use uuid::Uuid;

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
async fn promotion_round_trips_and_new_order_stores_money_defaults() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let promotion = PromotionRow {
        id: Uuid::now_v7(),
        vendor_id,
        code: "SAVE500".to_owned(),
        kind: "fixed".to_owned(),
        value: 500,
        active: true,
    };

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    PromotionShippingPort::create_promotion(&mut tx, &promotion)
        .await
        .unwrap_or_else(|e| panic!("create promotion: {e}"));
    let found = PromotionShippingPort::find_promotion_by_vendor_code(&mut tx, vendor_id, "SAVE500")
        .await
        .unwrap_or_else(|e| panic!("find promotion: {e}"))
        .unwrap_or_else(|| panic!("promotion must be readable"));
    assert_eq!(found.kind, "fixed");
    assert_eq!(found.value, 500);
    assert!(found.active);

    let order = draft_order(vendor_id);
    let created = OrderOutboxPort::create_order(&mut tx, &order)
        .await
        .unwrap_or_else(|e| panic!("create draft: {e}"));
    assert_eq!(created.discount_minor, 0);
    assert_eq!(created.shipping_minor, 0);
    assert_eq!(created.promotion_id, None);
    assert_eq!(created.shipping_quote_id, None);
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin read: {e}"));
    let loaded = OrderOutboxPort::get_order(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("get draft: {e}"))
        .unwrap_or_else(|| panic!("draft order must be readable"));
    assert_eq!(loaded.discount_minor, 0);
    assert_eq!(loaded.shipping_minor, 0);
    assert_eq!(loaded.promotion_id, None);
    StorageTx::rollback(tx)
        .await
        .unwrap_or_else(|e| panic!("rollback read: {e}"));
}

#[tokio::test]
async fn shipping_rate_and_quote_history_round_trip() {
    let (_schema, store) = migrated_store().await;
    let vendor_id = Uuid::now_v7();
    let order = draft_order(vendor_id);
    let rate = ShippingRateRow {
        id: Uuid::now_v7(),
        vendor_id,
        method_code: "STANDARD".to_owned(),
        amount_minor: 500,
        currency: "USD".to_owned(),
        active: true,
    };

    let mut tx = StoragePort::begin(&store)
        .await
        .unwrap_or_else(|e| panic!("begin: {e}"));
    OrderOutboxPort::create_order(&mut tx, &order)
        .await
        .unwrap_or_else(|e| panic!("create draft: {e}"));
    let stored_rate = PromotionShippingPort::create_shipping_rate(&mut tx, &rate)
        .await
        .unwrap_or_else(|e| panic!("create rate: {e}"));
    let found = PromotionShippingPort::find_active_shipping_rate(&mut tx, vendor_id, "STANDARD")
        .await
        .unwrap_or_else(|e| panic!("find rate: {e}"))
        .unwrap_or_else(|| panic!("rate must be readable"));
    assert_eq!(found.amount_minor, 500);
    assert_eq!(found.id, stored_rate.id);

    let quote = ShippingQuoteRow {
        id: Uuid::now_v7(),
        order_id: order.id,
        method_code: "STANDARD".to_owned(),
        amount_minor: 500,
        currency: "USD".to_owned(),
    };
    let stored_quote = PromotionShippingPort::insert_shipping_quote(&mut tx, &quote)
        .await
        .unwrap_or_else(|e| panic!("insert quote: {e}"));
    let history = PromotionShippingPort::list_shipping_quotes(&mut tx, order.id)
        .await
        .unwrap_or_else(|e| panic!("list quotes: {e}"));
    assert_eq!(history, vec![stored_quote]);
    StorageTx::commit(tx)
        .await
        .unwrap_or_else(|e| panic!("commit: {e}"));
}

#[tokio::test]
async fn migration_0013_keeps_existing_order_totals() {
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
    let replay = files
        .iter()
        .find(|path| {
            path.file_name().and_then(|name| name.to_str())
                == Some("0013_promotions_and_shipping.sql")
        })
        .cloned()
        .unwrap_or_else(|| panic!("0013 migration must exist"));
    for path in files.iter().filter(|path| *path < &replay) {
        let sql = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        // SAFETY: migration files are the committed schema scripts.
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("apply {}: {e}", path.display()));
    }

    let order_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO orders (id, vendor_id, currency, subtotal_minor, tax_minor, total_minor, state, idempotency_key) \
         VALUES ($1, $2, 'USD', 2000, 200, 2200, 'draft', $3)",
    )
    .bind(order_id)
    .bind(Uuid::now_v7())
    .bind(format!("legacy-{}", fake_id()))
    .execute(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("insert existing order: {e}"));

    let sql = std::fs::read_to_string(&replay).unwrap_or_else(|e| panic!("read 0013: {e}"));
    // SAFETY: 0013 is the committed additive migration.
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("apply 0013: {e}"));

    let row = sqlx::query(
        "SELECT total_minor, discount_minor, shipping_minor, promotion_id, shipping_quote_id \
         FROM orders WHERE id = $1",
    )
    .bind(order_id)
    .fetch_one(&mut conn)
    .await
    .unwrap_or_else(|e| panic!("read migrated order: {e}"));
    assert_eq!(row.get::<i64, _>("total_minor"), 2200);
    assert_eq!(row.get::<i64, _>("discount_minor"), 0);
    assert_eq!(row.get::<i64, _>("shipping_minor"), 0);
    assert_eq!(row.get::<Option<Uuid>, _>("promotion_id"), None);
    assert_eq!(row.get::<Option<Uuid>, _>("shipping_quote_id"), None);
}
